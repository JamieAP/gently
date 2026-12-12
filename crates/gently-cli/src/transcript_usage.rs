//! Per-response token usage from Claude Code transcripts.
//!
//! Claude hooks carry no usage, but the transcript they name does: every
//! assistant content block is one JSON line repeating its message's `id`,
//! `model` and final `usage`. A turn's transcript is flushed before `Stop`.
//! Reading is incremental from a stored byte offset, consumes complete lines
//! only, and is bounded per hook in bytes and in responses. Only counts,
//! enumerations and identifiers leave this module; no content, path or tool
//! data is kept or sealed.
//!
//! A forked or continued session copies earlier lines, keeping their message
//! ids and their own `sessionId`. Each response is therefore credited to the
//! session named in its line, and its span id derives from that session and
//! the message id, so every copy of it is the same span.

use gently_core::Status;
use gently_harness::{Attrs, RequestIdentity, RequestParent, SpanOp};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// How much one hook reads from one transcript; the rest waits for the next
/// event. The response bound keeps an event's usage to a few outbox rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub bytes: u64,
    pub responses: usize,
}

pub const LIMITS: Limits = Limits {
    bytes: 16 * 1024 * 1024,
    responses: 256,
};

/// One API response and the session whose transcript line reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub session_id: Option<String>,
    pub op: SpanOp,
}

/// What one bounded read produced and where the next read starts.
#[derive(Debug, PartialEq, Eq)]
pub struct Batch {
    pub responses: Vec<Response>,
    pub next_offset: u64,
    /// Identity of the file read, stored beside the offset: a different file
    /// at the same path is read from its start.
    pub file_id: String,
}

/// Device, inode and first-line length: changes when the file is replaced,
/// even by a longer one, and needs no content fingerprint.
pub(crate) fn file_id(file: &mut std::fs::File) -> std::io::Result<String> {
    let mut head = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.by_ref().take(64 * 1024).read_to_end(&mut head)?;
    let first = head
        .iter()
        .position(|b| *b == b'\n')
        .map_or_else(|| "open".to_string(), |n| n.to_string());
    #[cfg(unix)]
    let node = {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let node = String::from("-");
    Ok(format!("{node}:{first}"))
}

/// Read complete lines of `path` from `from` (from 0 when the file is not the
/// one `known_file` names, or shrank) up to the limits, returning one response
/// per message id, the last line of each winning.
pub fn read(
    path: &Path,
    from: u64,
    known_file: Option<&str>,
    limits: Limits,
    parent: &RequestParent,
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
    let (responses, consumed) = responses_from_lines(&buf, limits, parent);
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

/// Responses from complete lines, one per message id in first-seen order,
/// stopping before the line that would exceed the response bound. Returns
/// them with the number of bytes consumed.
pub fn responses_from_lines(
    bytes: &[u8],
    limits: Limits,
    parent: &RequestParent,
) -> (Vec<Response>, usize) {
    let mut found: Vec<(String, Response)> = Vec::new();
    let mut consumed = 0;
    while let Some(end) = bytes[consumed..].iter().position(|b| *b == b'\n') {
        let line = &bytes[consumed..consumed + end];
        if let Some((id, response)) = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|line| usage_op(&line, parent))
        {
            match found.iter().position(|(seen, _)| *seen == id) {
                Some(at) => found[at].1 = response,
                None if found.len() == limits.responses => break,
                None => found.push((id, response)),
            }
        }
        consumed += end + 1;
    }
    (found.into_iter().map(|(_, r)| r).collect(), consumed)
}

/// Mark a response as part of a turn.
pub fn stamp_turn(response: &mut Response, turn_id: &str) {
    response
        .op
        .observation_attrs_mut()
        .push(("gently.turn_id".into(), turn_id.into()));
}

/// The usage record of one assistant transcript line, keyed by message id.
/// Synthetic messages (local errors with zero usage) are not API responses.
pub fn usage_op(line: &Value, parent: &RequestParent) -> Option<(String, Response)> {
    if line.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let message = line.get("message")?;
    let id = token(message.get("id")?)?;
    let model = token(message.get("model")?)?;
    let usage = message.get("usage").filter(|usage| usage.is_object())?;
    let mut attrs: Attrs = vec![
        ("gently.event".into(), "TranscriptUsage".into()),
        ("gently.model".into(), model),
        ("gently.message.id".into(), id.clone()),
        ("gently.usage.source".into(), "transcript".into()),
    ];
    if let Some(request) = line.get("requestId").and_then(token) {
        attrs.push(("gently.request_id".into(), request));
    }
    if let Some(reason) = message
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|r| {
            matches!(
                *r,
                "end_turn" | "tool_use" | "max_tokens" | "stop_sequence" | "pause_turn" | "refusal"
            )
        })
    {
        attrs.push(("gently.stop_reason".into(), reason.into()));
    }
    for (key, path) in [
        ("input_tokens", &["input_tokens"][..]),
        ("output_tokens", &["output_tokens"]),
        ("cache_read_input_tokens", &["cache_read_input_tokens"]),
        (
            "cache_creation_input_tokens",
            &["cache_creation_input_tokens"],
        ),
        (
            "cache_creation_5m_input_tokens",
            &["cache_creation", "ephemeral_5m_input_tokens"],
        ),
        (
            "cache_creation_1h_input_tokens",
            &["cache_creation", "ephemeral_1h_input_tokens"],
        ),
        (
            "thinking_tokens",
            &["output_tokens_details", "thinking_tokens"],
        ),
        (
            "web_search_requests",
            &["server_tool_use", "web_search_requests"],
        ),
        (
            "web_fetch_requests",
            &["server_tool_use", "web_fetch_requests"],
        ),
    ] {
        if let Some(count) = path
            .iter()
            .try_fold(usage, |value, field| value.get(field))
            .and_then(Value::as_u64)
        {
            if count > 1_000_000_000_000 {
                return None;
            }
            attrs.push((format!("gently.usage.{key}"), count.to_string()));
        }
    }
    for (field, key) in [
        ("service_tier", "gently.service_tier"),
        ("speed", "gently.speed"),
    ] {
        if let Some(value) = usage.get(field).and_then(token) {
            attrs.push((key.into(), value));
        }
    }
    let op = SpanOp::ModelRequest {
        key: id.clone(),
        identity: RequestIdentity::Response,
        at_unix_nano: line
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_utc_timestamp),
        parent: parent.clone(),
        status: Status::Ok,
        attrs,
    };
    let session_id = line.get("sessionId").and_then(token);
    Some((id, Response { session_id, op }))
}

/// A short machine identifier: never free text. `<synthetic>` and anything
/// with spaces or markup is rejected.
fn token(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    let ok = (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@[]".contains(&b));
    ok.then(|| value.to_string())
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction]Z` as Unix nanoseconds.
pub fn parse_utc_timestamp(text: &str) -> Option<u64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let db = date.as_bytes();
    if db.len() != 10
        || db[4] != b'-'
        || db[7] != b'-'
        || !db[..4].iter().all(u8::is_ascii_digit)
        || !db[5..7].iter().all(u8::is_ascii_digit)
        || !db[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: i64 = date[..4].parse().ok()?;
    let month: i64 = date[5..7].parse().ok()?;
    let day: i64 = date[8..10].parse().ok()?;

    let (clock, fraction) = match time.split_once('.') {
        Some((c, f)) => {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (c, f)
        }
        None => (time, ""),
    };
    let cb = clock.as_bytes();
    if cb.len() != 8
        || cb[2] != b':'
        || cb[5] != b':'
        || !cb[..2].iter().all(u8::is_ascii_digit)
        || !cb[3..5].iter().all(u8::is_ascii_digit)
        || !cb[6..8].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let hour: u64 = clock[..2].parse().ok()?;
    let minute: u64 = clock[3..5].parse().ok()?;
    let second: u64 = clock[6..8].parse().ok()?;

    if !(1970..=2554).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
        || (second == 60 && !(hour == 23 && minute == 59))
    {
        return None;
    }
    let nanos: u64 = format!("{fraction:0<9}").parse().ok()?;
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour.checked_mul(3_600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?;
    seconds
        .checked_mul(1_000_000_000)?
        .checked_add(nanos)
        .filter(|&ns| ns <= i64::MAX as u64)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shape of a Claude Code 2.1.332 assistant transcript line; values invented.
    fn line(id: &str, output: u64, block: u64) -> Value {
        json!({
            "parentUuid": "u0", "isSidechain": false, "type": "assistant",
            "uuid": format!("u{block}"), "timestamp": "2026-11-30T18:30:37.250Z",
            "requestId": "req_synthetic", "sessionId": "s", "cwd": "/private/synthetic",
            "message": {"model": "claude-test-1", "id": id, "type": "message", "role": "assistant",
                "content": [{"type": "text", "text": "synthetic private reply"}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 2, "cache_creation_input_tokens": 7782,
                    "cache_read_input_tokens": 11810, "output_tokens": output,
                    "output_tokens_details": {"thinking_tokens": 96},
                    "server_tool_use": {"web_search_requests": 1, "web_fetch_requests": 0},
                    "service_tier": "standard",
                    "cache_creation": {"ephemeral_1h_input_tokens": 7782, "ephemeral_5m_input_tokens": 0},
                    "speed": "standard"}},
            "apiBlockIndex": block
        })
    }

    fn attrs(op: &SpanOp) -> &Attrs {
        op.observation_attrs()
    }

    #[test]
    fn one_op_per_message_from_its_last_block_with_numbers_only() {
        let mut bytes = Vec::new();
        for value in [
            line("msg_a", 10, 0),
            json!({"type": "user", "message": {"content": "synthetic prompt"}}),
            line("msg_a", 150, 1),
            line("msg_b", 5, 0),
        ] {
            bytes.extend(serde_json::to_vec(&value).unwrap());
            bytes.push(b'\n');
        }
        let (responses, consumed) = responses_from_lines(&bytes, LIMITS, &RequestParent::Context);
        assert_eq!(consumed, bytes.len());
        assert!(responses
            .iter()
            .all(|r| r.session_id.as_deref() == Some("s")));
        let ops: Vec<SpanOp> = responses.into_iter().map(|r| r.op).collect();
        assert_eq!(ops.len(), 2);
        let SpanOp::ModelRequest {
            key, at_unix_nano, ..
        } = &ops[0]
        else {
            panic!("expected a model request")
        };
        assert_eq!(key, "msg_a");
        assert_eq!(*at_unix_nano, Some(1_796_063_437_250_000_000));
        for (k, v) in [
            ("gently.model", "claude-test-1"),
            ("gently.request_id", "req_synthetic"),
            ("gently.stop_reason", "tool_use"),
            ("gently.usage.output_tokens", "150"),
            ("gently.usage.input_tokens", "2"),
            ("gently.usage.cache_read_input_tokens", "11810"),
            ("gently.usage.cache_creation_input_tokens", "7782"),
            ("gently.usage.cache_creation_1h_input_tokens", "7782"),
            ("gently.usage.cache_creation_5m_input_tokens", "0"),
            ("gently.usage.thinking_tokens", "96"),
            ("gently.usage.web_search_requests", "1"),
            ("gently.service_tier", "standard"),
            ("gently.usage.source", "transcript"),
        ] {
            assert!(attrs(&ops[0]).contains(&(k.into(), v.into())), "{k}");
        }
        let text = format!("{ops:?}");
        assert!(!text.contains("synthetic private reply"));
        assert!(!text.contains("/private/synthetic"));
    }

    #[test]
    fn synthetic_and_free_text_values_are_rejected() {
        let mut synthetic = line("msg_x", 0, 0);
        synthetic["message"]["model"] = json!("<synthetic>");
        assert!(usage_op(&synthetic, &RequestParent::Context).is_none());
        let mut odd = line("msg_y", 1, 0);
        odd["message"]["usage"]["service_tier"] = json!("private free text");
        odd["message"]["stop_reason"] = json!("private reason");
        let (_, response) = usage_op(&odd, &RequestParent::Context).unwrap();
        let op = response.op;
        assert!(!attrs(&op)
            .iter()
            .any(|(k, _)| k == "gently.service_tier" || k == "gently.stop_reason"));
    }

    #[test]
    fn reads_complete_lines_only_restarts_for_other_files_and_skips_giant_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let first = serde_json::to_string(&line("msg_1", 1, 0)).unwrap();
        let second = serde_json::to_string(&line("msg_2", 2, 0)).unwrap();
        let ctx = RequestParent::Context;
        std::fs::write(&path, format!("{first}\n{second}")).unwrap();
        let batch = read(&path, 0, None, LIMITS, &ctx).unwrap();
        assert_eq!(batch.responses.len(), 1, "the unterminated line waits");
        assert_eq!(batch.next_offset, first.len() as u64 + 1);
        std::fs::write(&path, format!("{first}\n{second}\n")).unwrap();
        let again = read(&path, batch.next_offset, Some(&batch.file_id), LIMITS, &ctx).unwrap();
        assert_eq!(again.responses.len(), 1);
        assert_eq!(again.next_offset, (first.len() + second.len() + 2) as u64);
        // An unknown or different file is read from its start.
        let fresh = read(&path, again.next_offset, Some("other"), LIMITS, &ctx).unwrap();
        assert_eq!(fresh.responses.len(), 2);
        let shrunk = read(&path, 10_000, Some(&again.file_id), LIMITS, &ctx).unwrap();
        assert_eq!(shrunk.responses.len(), 2);
        // A line beyond the byte bound is skipped, not re-read forever.
        let tiny = Limits {
            bytes: 8,
            responses: 10,
        };
        let skipped = read(&path, 0, None, tiny, &ctx).unwrap();
        assert_eq!((skipped.responses.len(), skipped.next_offset), (0, 8));
    }

    #[test]
    fn the_response_bound_stops_at_a_line_boundary_and_keeps_repeats() {
        let mut bytes = Vec::new();
        for (id, block) in [("a", 0), ("a", 1), ("b", 0), ("c", 0), ("b", 1)] {
            bytes.extend(serde_json::to_vec(&line(id, 1, block)).unwrap());
            bytes.push(b'\n');
        }
        let limits = Limits {
            bytes: 1 << 20,
            responses: 2,
        };
        let (responses, consumed) = responses_from_lines(&bytes, limits, &RequestParent::Context);
        assert_eq!(responses.len(), 2);
        let third = bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .nth(2)
            .unwrap()
            .0;
        assert_eq!(
            consumed,
            third + 1,
            "stops before the third distinct message"
        );
    }

    #[test]
    fn timestamp_parser_rejects_out_of_range_and_negative_components() {
        for bad in [
            "1969-12-31T23:59:59Z",
            "2600-01-01T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-01-01T-1:00:00Z",
            "2026-01-01T00:-1:00Z",
            "2026-01-01T00:00:-1Z",
            "2026-01-01T24:00:00Z",
        ] {
            assert_eq!(parse_utc_timestamp(bad), None, "{bad}");
        }
        assert!(parse_utc_timestamp("2024-02-29T12:00:00Z").is_some());
    }

    #[test]
    fn timestamps_parse_exactly_and_reject_malformed_text() {
        assert_eq!(parse_utc_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_utc_timestamp("2000-03-01T00:00:01.5Z"),
            Some(951_868_801_500_000_000)
        );
        for bad in [
            "2026-11-30T18:30:37",
            "2026-13-01T00:00:00Z",
            "2026-11-30 18:30:37Z",
            "2026-11-30T18:30:37.x1Z",
            "1969-12-31T23:59:59Z",
            "2026-01-01T12:00:00.Z",
            "+2026-+01-+01T+00:+00:+00Z",
            "2026-1-2T03:04:05Z",
            "2026-01-01T12:00:60Z",
        ] {
            assert_eq!(parse_utc_timestamp(bad), None, "{bad}");
        }
        assert_eq!(parse_utc_timestamp("2300-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_utc_timestamp("2262-04-11T23:47:16.854775807Z"),
            Some(i64::MAX as u64)
        );
        assert_eq!(parse_utc_timestamp("2262-04-11T23:47:16.854775808Z"), None);
        assert!(parse_utc_timestamp("2026-12-31T23:59:60Z").is_some());
    }
}
