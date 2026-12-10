//! High-level session exploration, normalization, time/ID resolution, and
//! bounded local content search shared by `gently mcp` and CLI query commands.

use crate::query_client::{
    QueryClient, RawMode, SpanFilters, SpanRow, StatsFilters, TraceFilters, TurnFilters,
    TurnSummary,
};
use anyhow::Result;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

const NANOS_PER_SEC: u128 = 1_000_000_000;
const MAX_SNIPPET_CHARS: usize = 240;
const MAX_PREVIEW_CHARS: usize = 160;
const MAX_REGEX_BYTES: usize = 1024;
const MAX_SEARCH_SPANS: u32 = 1000;

/// Typed, non-sensitive failures that MCP may surface cleanly to callers.
#[derive(Debug, thiserror::Error)]
pub enum ExploreError {
    #[error("invalid time bound: expected Unix nanoseconds, ISO-8601 date/timestamp, or duration like 30m, 2h, 7d")]
    InvalidTimeBound,
    #[error("provide trace_id or session_id")]
    MissingTraceOrSession,
    #[error("no matching trace found for that trace_id or session_id")]
    TraceNotFound,
    #[error("trace_id prefix matches multiple traces; provide a longer prefix or full trace_id")]
    AmbiguousTracePrefix,
    #[error("provide turn_id or ordinal")]
    MissingTurnSelector,
    #[error("no matching turn found for that turn_id or ordinal")]
    TurnNotFound,
    #[error("span_id not found in trace")]
    SpanNotFound,
    #[error("invalid regular expression pattern")]
    InvalidRegex,
    #[error("query must not be empty")]
    EmptyQuery,
    #[error("query searches public span metadata only and cannot be combined with raw=1; use search_content to search decrypted content")]
    MetadataQueryWithRaw,
    #[error("invalid tool_category: expected one of shell, file_read, file_write, search, subagent, web, mcp")]
    InvalidToolCategory,
    #[error("invalid status: expected 0/unset, 1/ok, or 2/error")]
    InvalidStatus,
}

pub(crate) fn is_telemetry_plumbing(name: &str) -> bool {
    name.starts_with("hook:")
        || matches!(
            name,
            "PreInvocation"
                | "PostInvocation"
                | "PostToolBatch"
                | "model_request"
                | "MessageDisplay"
                | "CwdChanged"
                | "Notification"
        )
}

pub(crate) fn normalize_status_filter(raw: Option<&str>) -> Result<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "0" | "unset" => "0",
        "1" | "ok" => "1",
        "2" | "error" => "2",
        _ => anyhow::bail!(ExploreError::InvalidStatus),
    };
    Ok(Some(normalized.to_string()))
}

pub(crate) fn zeroize_rows(rows: &mut [SpanRow]) {
    for row in rows {
        if let Some(blob) = row.attrs_json.as_mut() {
            blob.zeroize();
        }
    }
}

pub fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Resolve `last` + `since` + `until` into decimal Unix nanosecond bounds.
/// `last` overrides `since` (matching `token_usage`'s `last_days` behavior).
pub fn resolve_time_bounds(
    last: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let now = now_unix_nanos();
    let resolved_since = match last.map(str::trim).filter(|s| !s.is_empty()) {
        Some(window) => Some(parse_relative_window(window, now)?),
        None => since
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| parse_time_bound(s, false, now))
            .transpose()?,
    };
    let resolved_until = until
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| parse_time_bound(s, true, now))
        .transpose()?;
    Ok((resolved_since, resolved_until))
}

/// Parse decimal Unix nanos, relative duration (`30m`, `2h`, `7d`, `2w`),
/// ISO-8601 date (`YYYY-MM-DD`), or ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`).
pub fn parse_time_bound(raw: &str, is_until: bool, now_nanos: u128) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    if trimmed.len() <= 19
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && trimmed.parse::<i64>().is_ok()
    {
        return Ok(trimmed.to_string());
    }
    if let Ok(rel) = parse_relative_window(trimmed, now_nanos) {
        return Ok(rel);
    }
    parse_iso8601_nanos(trimmed, is_until)
}

pub fn parse_relative_window(raw: &str, now_nanos: u128) -> Result<String> {
    let trimmed = raw.trim();
    if !trimmed.is_ascii() || trimmed.len() < 2 {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let (num, unit) = trimmed.split_at(trimmed.len() - 1);
    if !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let count: u128 = num
        .parse()
        .ok()
        .filter(|&v| v > 0 && v <= 36_600)
        .ok_or(ExploreError::InvalidTimeBound)?;
    let secs: u128 = match unit {
        "s" | "S" => count,
        "m" | "M" => count * 60,
        "h" | "H" => count * 3600,
        "d" | "D" => count * 86_400,
        "w" | "W" => count * 7 * 86_400,
        _ => return Err(ExploreError::InvalidTimeBound.into()),
    };
    let delta = secs.saturating_mul(NANOS_PER_SEC);
    Ok(now_nanos.saturating_sub(delta).to_string())
}

fn parse_iso8601_nanos(raw: &str, is_until: bool) -> Result<String> {
    let (date_part, rest) = match raw.split_once(['T', 't', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (raw, None),
    };
    let mut parts = date_part.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ExploreError::InvalidTimeBound.into());
    };
    if y.len() != 4
        || m.len() != 2
        || d.len() != 2
        || !y.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
        || !d.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let year: i64 = y.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
    let month: u32 = m.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
    let day: u32 = d.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let days = days_from_civil(year, month, day)?;
    let Some(time_raw) = rest else {
        let base = days as u128 * 86_400 * NANOS_PER_SEC;
        let nanos = if is_until {
            base + 86_400 * NANOS_PER_SEC - 1
        } else {
            base
        };
        if nanos > i64::MAX as u128 {
            return Err(ExploreError::InvalidTimeBound.into());
        }
        return Ok(nanos.to_string());
    };

    let (clock, tz_offset_secs) = split_timezone(time_raw)?;
    let (hms, frac_nanos) = match clock.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ExploreError::InvalidTimeBound.into());
            }
            let mut padded = frac.to_string();
            while padded.len() < 9 {
                padded.push('0');
            }
            let nanos: u128 = padded.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
            (hms, nanos)
        }
        None => (clock, 0),
    };
    let mut tparts = hms.split(':');
    let hour: u32 = tparts
        .next()
        .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .ok_or(ExploreError::InvalidTimeBound)?;
    let minute: u32 = tparts
        .next()
        .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .ok_or(ExploreError::InvalidTimeBound)?;
    let second: u32 = match tparts.next() {
        Some(s) if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().map_err(|_| ExploreError::InvalidTimeBound)?
        }
        None => 0,
        _ => return Err(ExploreError::InvalidTimeBound.into()),
    };
    if tparts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let total_secs = days
        .checked_mul(86_400)
        .and_then(|v| {
            v.checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))
        })
        .and_then(|v| v.checked_sub(tz_offset_secs))
        .filter(|&v| v >= 0)
        .ok_or(ExploreError::InvalidTimeBound)?;
    let nanos = (total_secs as u128) * NANOS_PER_SEC + frac_nanos;
    if nanos > i64::MAX as u128 {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    Ok(nanos.to_string())
}

fn split_timezone(raw: &str) -> Result<(&str, i64)> {
    if let Some(clock) = raw.strip_suffix(['Z', 'z']) {
        return Ok((clock, 0));
    }
    if raw.is_ascii() && raw.len() >= 6 {
        let sign_pos = raw.len() - 6;
        let sign = raw.as_bytes()[sign_pos];
        if (sign == b'+' || sign == b'-') && raw.as_bytes()[sign_pos + 3] == b':' {
            let hh_str = &raw[sign_pos + 1..sign_pos + 3];
            let mm_str = &raw[sign_pos + 4..sign_pos + 6];
            if !hh_str.bytes().all(|b| b.is_ascii_digit())
                || !mm_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ExploreError::InvalidTimeBound.into());
            }
            let hh: i64 = hh_str.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
            let mm: i64 = mm_str.parse().map_err(|_| ExploreError::InvalidTimeBound)?;
            if hh > 23 || mm > 59 {
                return Err(ExploreError::InvalidTimeBound.into());
            }
            let offset = hh * 3600 + mm * 60;
            return Ok((
                &raw[..sign_pos],
                if sign == b'-' { -offset } else { offset },
            ));
        }
    }
    Ok((raw, 0))
}

/// Howard Hinnant's civil-to-days algorithm (UTC, days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> Result<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return Err(ExploreError::InvalidTimeBound.into()),
    };
    if day > max_day {
        return Err(ExploreError::InvalidTimeBound.into());
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok(era * 146_097 + doe as i64 - 719_468)
}

/// Howard Hinnant's days-to-civil algorithm, formatted as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_iso_utc(nanos: &str) -> Option<String> {
    let total_nanos: u128 = nanos.parse().ok()?;
    let secs = i64::try_from(total_nanos / NANOS_PER_SEC).ok()?;
    let millis = (total_nanos % NANOS_PER_SEC) / 1_000_000;
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}

pub fn duration_ms(start: Option<&str>, end: Option<&str>) -> Option<f64> {
    let s: u128 = start?.parse().ok()?;
    let e: u128 = end?.parse().ok()?;
    let diff = e.checked_sub(s)?;
    Some((diff as f64) / 1_000_000.0)
}

pub fn status_label(status: i64) -> &'static str {
    match status {
        1 => "ok",
        2 => "error",
        _ => "unset",
    }
}

/// Cross-harness semantic category for a tool name (matches Worker `TOOL_CATEGORIES`).
pub fn tool_category(tool_name: &str) -> &'static str {
    let lower = tool_name.to_ascii_lowercase();
    if lower.starts_with("mcp_") || lower == "call_mcp_tool" {
        return "mcp";
    }
    match lower.as_str() {
        "bash" | "exec_command" | "shell" | "shell_command" | "run_command" | "command_status"
        | "send_command_input" => "shell",
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item"
        | "notebookread" | "list_dir" => "file_read",
        "edit"
        | "write"
        | "multiedit"
        | "notebookedit"
        | "apply_patch"
        | "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => "file_write",
        "grep" | "glob" | "find_by_name" | "grep_search" | "ls" => "search",
        "agent" | "task" | "invoke_subagent" | "spawn_agent" | "send_message" | "wait"
        | "swarm" => "subagent",
        "webfetch" | "websearch" | "search_web" | "read_url_content" => "web",
        _ => "other",
    }
}

/// Decoded OTLP attribute map whose JSON values are zeroized on drop.
pub struct ZeroizingAttrMap(BTreeMap<String, Value>);

impl std::ops::Deref for ZeroizingAttrMap {
    type Target = BTreeMap<String, Value>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ZeroizingAttrMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingAttrMap {
    fn drop(&mut self) {
        for v in self.0.values_mut() {
            crate::local_raw::zeroize_json_value(v);
        }
    }
}

impl<'a> IntoIterator for &'a ZeroizingAttrMap {
    type Item = (&'a String, &'a Value);
    type IntoIter = std::collections::btree_map::Iter<'a, String, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl ZeroizingAttrMap {
    fn into_map(mut self) -> Map<String, Value> {
        std::mem::take(&mut self.0).into_iter().collect()
    }

    fn insert_zeroizing(&mut self, key: String, value: Value) {
        if let Some(mut displaced) = self.0.insert(key, value) {
            crate::local_raw::zeroize_json_value(&mut displaced);
        }
    }
}

/// Decode an OTLP JSON attribute array (`[{key, value: {stringValue|...}}]`) into a flat map.
pub fn decode_otlp_kv(blob: Option<&str>) -> ZeroizingAttrMap {
    let mut out = ZeroizingAttrMap(BTreeMap::new());
    let Some(blob) = blob else {
        return out;
    };
    let Ok(Value::Array(mut items)) = crate::json_fidelity::parse(blob) else {
        return out;
    };
    for item in &mut items {
        let Some(key) = item.get("key").and_then(Value::as_str).map(str::to_owned) else {
            crate::local_raw::zeroize_json_value(item);
            continue;
        };
        if let Some(val) = item.get("value").and_then(decode_any_value) {
            out.insert_zeroizing(key, val);
        }
        crate::local_raw::zeroize_json_value(item);
    }
    out
}

fn decode_any_value(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    if let Some(s) = obj.get("stringValue") {
        return Some(s.clone());
    }
    if let Some(i) = obj.get("intValue") {
        return Some(i.clone());
    }
    if let Some(d) = obj.get("doubleValue") {
        return Some(d.clone());
    }
    if let Some(b) = obj.get("boolValue") {
        return Some(b.clone());
    }
    if let Some(arr) = obj
        .get("arrayValue")
        .and_then(|a| a.get("values"))
        .and_then(Value::as_array)
    {
        return Some(Value::Array(
            arr.iter().filter_map(decode_any_value).collect(),
        ));
    }
    if let Some(kvs) = obj
        .get("kvlistValue")
        .and_then(|k| k.get("values"))
        .and_then(Value::as_array)
    {
        let mut map = Map::new();
        for kv in kvs {
            if let (Some(k), Some(val)) = (
                kv.get("key").and_then(Value::as_str),
                kv.get("value").and_then(decode_any_value),
            ) {
                map.insert(k.to_string(), val);
            }
        }
        return Some(Value::Object(map));
    }
    None
}

/// Flat, human- and agent-friendly view of a `SpanRow` (no double-encoded OTLP blobs).
pub fn compact_span(row: &SpanRow) -> Value {
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let resource = decode_otlp_kv(row.resource_json.as_deref());
    let start = row
        .effective_start_unix_nano
        .as_deref()
        .unwrap_or(&row.start_unix_nano);
    let end = row
        .effective_end_unix_nano
        .as_deref()
        .or(row.end_unix_nano.as_deref());
    let mut obj = Map::new();
    obj.insert("span_id".into(), json!(row.span_id));
    obj.insert("trace_id".into(), json!(row.trace_id));
    if let Some(parent) = &row.parent_span_id {
        obj.insert("parent_span_id".into(), json!(parent));
    }
    obj.insert("name".into(), json!(row.name));
    obj.insert("status".into(), json!(status_label(row.status)));
    obj.insert("status_code".into(), json!(row.status));
    obj.insert("start_unix_nano".into(), json!(row.start_unix_nano));
    if let Some(iso) = format_iso_utc(&row.start_unix_nano) {
        obj.insert("start_iso".into(), json!(iso));
    }
    if let Some(e) = &row.end_unix_nano {
        obj.insert("end_unix_nano".into(), json!(e));
        if let Some(iso) = format_iso_utc(e) {
            obj.insert("end_iso".into(), json!(iso));
        }
    }
    if let Some(ms) = duration_ms(Some(start), end) {
        obj.insert("duration_ms".into(), json!((ms * 100.0).round() / 100.0));
    }
    if let Some(s) = &row.session_id {
        obj.insert("session_id".into(), json!(s));
    }
    if let Some(h) = &row.harness {
        obj.insert("harness".into(), json!(h));
    }
    if let Some(t) = &row.tool_name {
        obj.insert("tool_name".into(), json!(t));
        obj.insert("tool_category".into(), json!(tool_category(t)));
    }
    if let Some(tu) = &row.tool_use_id {
        obj.insert("tool_use_id".into(), json!(tu));
    }
    if let Some(turn) = &row.turn_id {
        obj.insert("turn_id".into(), json!(turn));
    }
    if !attrs.is_empty() {
        obj.insert("attrs".into(), Value::Object(attrs.into_map()));
    }
    if !resource.is_empty() {
        obj.insert("resource".into(), Value::Object(resource.into_map()));
    }
    Value::Object(obj)
}

pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut cleaned = zeroize::Zeroizing::new(
        text.chars()
            .map(|c| {
                if c == '\n' || c == '\r' || c == '\t' {
                    ' '
                } else {
                    c
                }
            })
            .collect::<String>(),
    );
    let trimmed = cleaned.trim();
    let count = trimmed.chars().count();
    let out = if count <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    };
    cleaned.zeroize();
    out
}

/// Resolve either a `trace_id` (full 32-hex or unambiguous prefix) or `session_id` to a `trace_id`.
pub async fn resolve_trace_id(
    client: &QueryClient,
    trace_id: Option<&str>,
    session_id: Option<&str>,
) -> Result<String> {
    let trace_id = trace_id.map(str::trim).filter(|s| !s.is_empty());
    let session_id = session_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(tid) = trace_id {
        let is_short_hex_prefix =
            (4..32).contains(&tid.len()) && tid.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_short_hex_prefix {
            let is_uuid = tid.len() == 36
                && tid.as_bytes().get(8) == Some(&b'-')
                && tid.as_bytes().get(13) == Some(&b'-')
                && tid.as_bytes().get(18) == Some(&b'-')
                && tid.as_bytes().get(23) == Some(&b'-')
                && tid
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit());
            if is_uuid {
                let tid_lower = tid.to_ascii_lowercase();
                for candidate in [tid, tid_lower.as_str()] {
                    let exact = client
                        .traces(&TraceFilters {
                            session_id: Some(candidate.to_string()),
                            limit: Some(5),
                            ..Default::default()
                        })
                        .await?;
                    if let Some(first) = exact.first() {
                        return Ok(first.trace_id.clone());
                    }
                    if tid_lower == tid {
                        break;
                    }
                }
            }
            return Ok(tid.to_string());
        }
        // Treat a 4..31-char hex string as a trace_id prefix against recent traces.
        let tid_lower = tid.to_ascii_lowercase();
        let recent = client
            .traces(&TraceFilters {
                limit: Some(250),
                order: Some("last_activity_desc".into()),
                ..Default::default()
            })
            .await?;
        if let Some(exact) = recent.iter().find(|t| {
            t.trace_id.eq_ignore_ascii_case(&tid_lower)
                || t.session_id
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&tid_lower))
        }) {
            return Ok(exact.trace_id.clone());
        }
        let matches: Vec<&str> = recent
            .iter()
            .filter(|t| {
                t.trace_id.to_ascii_lowercase().starts_with(&tid_lower)
                    || t.session_id
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().starts_with(&tid_lower))
            })
            .map(|t| t.trace_id.as_str())
            .collect();
        return match matches.as_slice() {
            [only] => Ok((*only).to_string()),
            [] => Ok(tid.to_string()), // pass through for exact non-hex/custom trace IDs
            _ => Err(ExploreError::AmbiguousTracePrefix.into()),
        };
    }
    let Some(sid) = session_id else {
        return Err(ExploreError::MissingTraceOrSession.into());
    };
    let exact = client
        .traces(&TraceFilters {
            session_id: Some(sid.to_string()),
            limit: Some(5),
            ..Default::default()
        })
        .await?;
    if let Some(first) = exact.first() {
        return Ok(first.trace_id.clone());
    }
    let recent = client
        .traces(&TraceFilters {
            limit: Some(250),
            order: Some("last_activity_desc".into()),
            ..Default::default()
        })
        .await?;
    let matches: Vec<&str> = recent
        .iter()
        .filter(|t| t.session_id.as_deref().is_some_and(|s| s.starts_with(sid)))
        .map(|t| t.trace_id.as_str())
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).to_string()),
        [] => Err(ExploreError::TraceNotFound.into()),
        _ => Err(ExploreError::AmbiguousTracePrefix.into()),
    }
}

/// Resolve `turn_id` or `ordinal` (positive 1-based or negative from end, e.g. `-1` = latest turn).
pub async fn resolve_turn_id(
    client: &QueryClient,
    trace_id: &str,
    turn_id: Option<&str>,
    ordinal: Option<i64>,
) -> Result<String> {
    if let Some(id) = turn_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    let Some(ord) = ordinal else {
        return Err(ExploreError::MissingTurnSelector.into());
    };
    let turns = client
        .turns(
            trace_id,
            &TurnFilters {
                order: Some("start_asc".into()),
                limit: Some(1000),
                ..Default::default()
            },
        )
        .await?;
    select_turn_by_ordinal(&turns, ord)
}

pub fn select_turn_by_ordinal(turns: &[TurnSummary], ordinal: i64) -> Result<String> {
    if turns.is_empty() || ordinal == 0 {
        return Err(ExploreError::TurnNotFound.into());
    }
    if ordinal < 0 {
        let back = ordinal.unsigned_abs() as usize;
        return turns
            .len()
            .checked_sub(back)
            .and_then(|idx| turns.get(idx))
            .map(|t| t.turn_id.clone())
            .ok_or_else(|| ExploreError::TurnNotFound.into());
    }
    if let Some(found) = turns.iter().find(|t| t.ordinal == Some(ordinal)) {
        return Ok(found.turn_id.clone());
    }
    turns
        .get((ordinal - 1) as usize)
        .map(|t| t.turn_id.clone())
        .ok_or_else(|| ExploreError::TurnNotFound.into())
}

/// Extract touched file paths and actions (`read`, `write`, `search`, `other`) from one span.
pub fn extract_span_files(row: &SpanRow) -> Vec<(String, &'static str, String)> {
    let Some(tool) = row.tool_name.as_deref() else {
        return Vec::new();
    };
    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    let Some(input_raw) = attrs.get("gently.tool_input").and_then(Value::as_str) else {
        return Vec::new();
    };
    let action = match tool_category(tool) {
        "file_read" => "read",
        "file_write" => "write",
        "search" => "search",
        _ => "other",
    };
    let mut paths = BTreeSet::new();
    if let Ok(mut parsed) = crate::json_fidelity::parse(input_raw) {
        collect_paths_from_json(&parsed, &mut paths);
        crate::local_raw::zeroize_json_value(&mut parsed);
    }
    // Codex apply_patch plain-text patch header extraction.
    for line in input_raw.lines() {
        for prefix in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let path = rest.trim();
                if !path.is_empty() && path.len() <= 512 {
                    paths.insert(path.to_string());
                }
            }
        }
    }
    paths
        .into_iter()
        .map(|path| (path, action, tool.to_string()))
        .collect()
}

fn collect_paths_from_json(value: &Value, out: &mut BTreeSet<String>) {
    const PATH_KEYS: &[&str] = &[
        "file_path",
        "path",
        "Path",
        "TargetFile",
        "AbsolutePath",
        "NotebookPath",
        "SearchPath",
        "DirectoryPath",
        "SearchDirectory",
        "notebook_path",
    ];
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if PATH_KEYS.contains(&k.as_str()) {
                    if let Some(s) = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && s.len() <= 512)
                    {
                        out.insert(s.to_string());
                    }
                } else if matches!(v, Value::Object(_) | Value::Array(_)) {
                    collect_paths_from_json(v, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(64) {
                collect_paths_from_json(item, out);
            }
        }
        _ => {}
    }
}

/// Build a compact, high-signal session overview in one tool call.
pub async fn session_overview(
    client: &QueryClient,
    state_dir: &Path,
    trace_id: &str,
    raw: RawMode,
) -> Result<Value> {
    client.check_raw(raw)?;
    let turns = client
        .turns(
            trace_id,
            &TurnFilters {
                order: Some("start_asc".into()),
                limit: Some(1000),
                ..Default::default()
            },
        )
        .await?;
    let stats = client
        .stats(&StatsFilters {
            trace_id: Some(trace_id.to_string()),
            turn_id: None,
        })
        .await?;
    // Assemble the full trace in metadata-only mode so large sessions (thousands
    // of spans with big tool outputs) never hit the 8 MiB raw budget.
    let rows = client.trace(trace_id, RawMode::Metadata).await?;
    // When raw=1 is requested, query only canonical turn/Stop spans so
    // hook_payload blobs on hook receipts do not waste RawBudget or limit=200.
    let mut raw_preview_rows = if raw == RawMode::Resolve {
        client
            .spans(
                &SpanFilters {
                    trace_id: Some(trace_id.to_string()),
                    name: Some("turn:*,Stop".into()),
                    limit: Some(200),
                    order: Some("start_asc".into()),
                    ..Default::default()
                },
                RawMode::Resolve,
            )
            .await?
    } else {
        Vec::new()
    };

    let mut session_id: Option<String> = None;
    let mut harness: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut models = BTreeSet::new();
    let mut start_min: Option<String> = None;
    let mut end_max: Option<String> = None;
    let mut subagents = Vec::new();
    let mut errors = Vec::new();
    let mut turn_tools: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    struct ZeroizingPreviewMap(BTreeMap<String, String>);
    impl Drop for ZeroizingPreviewMap {
        fn drop(&mut self) {
            for val in self.0.values_mut() {
                val.zeroize();
            }
        }
    }
    let mut turn_prompt_preview = ZeroizingPreviewMap(BTreeMap::new());
    let mut turn_response_preview = ZeroizingPreviewMap(BTreeMap::new());

    for row in &raw_preview_rows {
        let attrs = decode_otlp_kv(row.attrs_json.as_deref());
        if let Some(turn_id) = &row.turn_id {
            if !turn_prompt_preview.0.contains_key(turn_id) {
                if let Some(prompt) = attrs.get("gently.prompt").and_then(Value::as_str) {
                    turn_prompt_preview
                        .0
                        .insert(turn_id.clone(), truncate_preview(prompt, MAX_PREVIEW_CHARS));
                }
            }
            if !turn_response_preview.0.contains_key(turn_id) {
                if let Some(resp) = attrs
                    .get("gently.assistant")
                    .or_else(|| attrs.get("gently.assistant_message"))
                    .or_else(|| attrs.get("gently.response"))
                    .and_then(Value::as_str)
                {
                    turn_response_preview
                        .0
                        .insert(turn_id.clone(), truncate_preview(resp, MAX_PREVIEW_CHARS));
                }
            }
        }
    }
    zeroize_rows(&mut raw_preview_rows);

    for row in &rows {
        if session_id.is_none() {
            session_id = row.session_id.clone();
        }
        if harness.is_none() {
            harness = row.harness.clone();
        }
        if cwd.is_none() {
            cwd = row.resource_attr("gently.cwd");
        }
        if start_min
            .as_deref()
            .is_none_or(|cur| compare_nanos(&row.start_unix_nano, cur).is_lt())
        {
            start_min = Some(row.start_unix_nano.clone());
        }
        let row_end = row.end_unix_nano.as_deref().unwrap_or(&row.start_unix_nano);
        if end_max
            .as_deref()
            .is_none_or(|cur| compare_nanos(row_end, cur).is_gt())
        {
            end_max = Some(row_end.to_string());
        }

        let attrs = decode_otlp_kv(row.attrs_json.as_deref());
        if let Some(m) = attrs
            .get("gently.model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            models.insert(m.to_string());
        }
        if let (Some(turn_id), Some(tool)) = (&row.turn_id, &row.tool_name) {
            let is_perm = attrs
                .get("gently.event")
                .and_then(Value::as_str)
                .is_some_and(|e| matches!(e, "PermissionRequest" | "PermissionDenied"));
            if !is_perm {
                *turn_tools
                    .entry(turn_id.clone())
                    .or_default()
                    .entry(tool.clone())
                    .or_insert(0) += 1;
            }
        }
        if row.name.starts_with("agent:") {
            let eff_start = row
                .effective_start_unix_nano
                .as_deref()
                .unwrap_or(&row.start_unix_nano);
            let eff_end = row
                .effective_end_unix_nano
                .as_deref()
                .or(row.end_unix_nano.as_deref());
            subagents.push(json!({
                "span_id": row.span_id,
                "name": row.name,
                "agent_id": attrs.get("gently.agent_id"),
                "agent_type": attrs.get("gently.agent_type"),
                "status": status_label(row.status),
                "start_iso": format_iso_utc(eff_start),
                "duration_ms": duration_ms(Some(eff_start), eff_end),
            }));
        }
        if row.status == 2 && row.tool_name.is_some() {
            errors.push(json!({
                "span_id": row.span_id,
                "turn_id": row.turn_id,
                "tool_name": row.tool_name,
                "tool_category": row.tool_name.as_deref().map(tool_category),
                "start_iso": format_iso_utc(&row.start_unix_nano),
            }));
        }
    }

    let usage = match crate::usage_report::price_table(state_dir, None) {
        Ok(prices) => {
            let filters = crate::usage_report::UsageFilters {
                group_by: vec!["model".into()],
                trace_id: Some(trace_id.to_string()),
                limit: Some(20),
                ..Default::default()
            };
            match crate::usage_report::report(client, &filters, prices.as_ref()).await {
                Ok(report) => report.to_json().ok().map(|v| {
                    json!({
                        "totals": v.get("totals"),
                        "by_model": v.get("groups"),
                        "recorded": v.get("recorded"),
                    })
                }),
                Err(_) => None,
            }
        }
        Err(_) => None,
    };

    let turn_digests: Vec<Value> = turns
        .iter()
        .map(|t| {
            let mut item = json!({
                "ordinal": t.ordinal,
                "turn_id": t.turn_id,
                "start_iso": t.start.as_deref().and_then(format_iso_utc),
                "duration_ms": duration_ms(t.start.as_deref(), t.end.as_deref()),
                "span_count": t.span_count,
                "tool_count": t.tool_count,
                "error_count": t.error_count,
                "prompt_bytes": t.prompt_bytes,
                "tools": turn_tools.get(&t.turn_id).cloned().unwrap_or_default(),
                "usage": t.usage,
            });
            if let Some(p) = turn_prompt_preview.0.get(&t.turn_id) {
                item["prompt_preview"] = json!(p);
            }
            if let Some(r) = turn_response_preview.0.get(&t.turn_id) {
                item["response_preview"] = json!(r);
            }
            item
        })
        .collect();

    Ok(json!({
        "trace_id": trace_id,
        "session_id": session_id,
        "harness": harness,
        "cwd": cwd,
        "models": models.into_iter().collect::<Vec<_>>(),
        "start_iso": start_min.as_deref().and_then(format_iso_utc),
        "end_iso": end_max.as_deref().and_then(format_iso_utc),
        "duration_ms": duration_ms(start_min.as_deref(), end_max.as_deref()),
        "span_count": rows.len(),
        "turn_count": turns.len(),
        "subagent_count": subagents.len(),
        "error_count": errors.len(),
        "top_tools": stats,
        "usage": usage,
        "subagents": subagents,
        "errors": errors.into_iter().take(25).collect::<Vec<_>>(),
        "turns": turn_digests,
    }))
}

pub async fn get_waterfall(
    client: &QueryClient,
    trace_id: &str,
    turn_id: Option<&str>,
) -> Result<String> {
    let rows = match turn_id {
        Some(tid) => client.turn(trace_id, tid, RawMode::Metadata).await?,
        None => client.trace(trace_id, RawMode::Metadata).await?,
    };
    crate::waterfall::render(&rows)
}

pub async fn list_errors(
    client: &QueryClient,
    mut filters: SpanFilters,
    raw: RawMode,
) -> Result<Value> {
    filters.status = Some("2".into());
    if filters.limit.is_none() {
        filters.limit = Some(50);
    }
    let mut rows = client.spans(&filters, raw).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let attrs = decode_otlp_kv(row.attrs_json.as_deref());
            let mut obj = json!({
                "span_id": row.span_id,
                "trace_id": row.trace_id,
                "session_id": row.session_id,
                "turn_id": row.turn_id,
                "harness": row.harness,
                "name": row.name,
                "tool_name": row.tool_name,
                "tool_category": row.tool_name.as_deref().map(tool_category),
                "start_iso": format_iso_utc(&row.start_unix_nano),
                "duration_ms": duration_ms(Some(&row.start_unix_nano), row.end_unix_nano.as_deref()),
                "cwd": row.resource_attr("gently.cwd"),
            });
            if raw == RawMode::Resolve {
                for (src, dst) in [
                    ("gently.tool_input", "tool_input_preview"),
                    ("gently.tool_error", "tool_error_preview"),
                    ("gently.tool_response", "tool_output_preview"),
                    ("gently.tool_output", "tool_output_preview"),
                    ("gently.error", "error_preview"),
                    ("gently.error_details", "error_details_preview"),
                ] {
                    if let Some(val) = attrs.get(src).and_then(Value::as_str) {
                        obj[dst] = json!(truncate_preview(val, MAX_SNIPPET_CHARS));
                    }
                }
            }
            if let Some(val) = attrs.get("gently.event").and_then(Value::as_str) {
                obj["event"] = json!(val);
            }
            obj
        })
        .collect();
    if raw == RawMode::Resolve {
        zeroize_rows(&mut rows);
    }
    Ok(json!({
        "count": items.len(),
        "errors": items,
    }))
}

pub async fn get_span_context(
    client: &QueryClient,
    trace_id: &str,
    span_id: &str,
    window: usize,
    raw: RawMode,
) -> Result<Value> {
    client.check_raw(raw)?;
    let rows = client.trace(trace_id, RawMode::Metadata).await?;
    let idx = rows
        .iter()
        .position(|r| r.span_id == span_id)
        .ok_or(ExploreError::SpanNotFound)?;
    let by_id: BTreeMap<&str, &SpanRow> = rows.iter().map(|r| (r.span_id.as_str(), r)).collect();

    let mut ancestors = Vec::new();
    let mut cur = rows[idx].parent_span_id.as_deref();
    let mut seen = BTreeSet::new();
    while let Some(pid) = cur {
        if !seen.insert(pid) || ancestors.len() >= 32 {
            break;
        }
        let Some(parent) = by_id.get(pid) else {
            break;
        };
        ancestors.push(json!({
            "span_id": parent.span_id,
            "name": parent.name,
            "turn_id": parent.turn_id,
            "status": status_label(parent.status),
            "start_iso": format_iso_utc(&parent.start_unix_nano),
        }));
        cur = parent.parent_span_id.as_deref();
    }
    ancestors.reverse();

    let start = idx.saturating_sub(window);
    let end = (idx + window + 1).min(rows.len());
    let mut slice = rows[start..end].to_vec();
    if raw == RawMode::Resolve {
        client.resolve_rows(&mut slice, raw).await?;
    }
    let rel_idx = idx - start;
    let before: Vec<Value> = slice[..rel_idx].iter().map(compact_span).collect();
    let span = compact_span(&slice[rel_idx]);
    let after: Vec<Value> = slice[rel_idx + 1..].iter().map(compact_span).collect();
    if raw == RawMode::Resolve {
        zeroize_rows(&mut slice);
    }

    Ok(json!({
        "trace_id": trace_id,
        "ancestors": ancestors,
        "before": before,
        "span": span,
        "after": after,
    }))
}

pub async fn list_subagents(client: &QueryClient, trace_id: &str) -> Result<Value> {
    let rows = client.trace(trace_id, RawMode::Metadata).await?;
    let mut agent_spans: BTreeMap<String, Value> = BTreeMap::new();
    let mut child_counts: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();

    for row in &rows {
        let attrs = decode_otlp_kv(row.attrs_json.as_deref());
        if let Some(aid) = attrs
            .get("gently.agent_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let entry = child_counts.entry(aid.to_string()).or_insert((0, 0, 0));
            entry.0 += 1;
            if row.tool_name.is_some() {
                entry.1 += 1;
                if row.status == 2 {
                    entry.2 += 1;
                }
            }
            if row.name.starts_with("agent:") || !agent_spans.contains_key(aid) {
                let eff_start = row
                    .effective_start_unix_nano
                    .as_deref()
                    .unwrap_or(&row.start_unix_nano);
                let eff_end = row
                    .effective_end_unix_nano
                    .as_deref()
                    .or(row.end_unix_nano.as_deref());
                agent_spans.insert(
                    aid.to_string(),
                    json!({
                        "agent_id": aid,
                        "agent_type": attrs.get("gently.agent_type"),
                        "span_id": row.span_id,
                        "parent_span_id": row.parent_span_id,
                        "turn_id": row.turn_id,
                        "name": row.name,
                        "status": status_label(row.status),
                        "start_iso": format_iso_utc(eff_start),
                        "end_iso": eff_end.and_then(format_iso_utc),
                        "duration_ms": duration_ms(Some(eff_start), eff_end),
                    }),
                );
            }
        }
    }

    let items: Vec<Value> = agent_spans
        .into_iter()
        .map(|(aid, mut info)| {
            let (spans, tools, errs) = child_counts.get(&aid).copied().unwrap_or((0, 0, 0));
            info["span_count"] = json!(spans);
            info["tool_count"] = json!(tools);
            info["error_count"] = json!(errs);
            info
        })
        .collect();
    Ok(json!({
        "trace_id": trace_id,
        "count": items.len(),
        "subagents": items,
    }))
}

pub async fn files_touched(
    client: &QueryClient,
    trace_id: &str,
    turn_id: Option<&str>,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let rows = match turn_id {
        Some(tid) => client.turn(trace_id, tid, RawMode::Metadata).await?,
        None => client.trace(trace_id, RawMode::Metadata).await?,
    };
    let mut tool_rows = Vec::new();
    for row in rows {
        if row.tool_name.is_some()
            && !crate::local_raw::row_references_for_fields(&row, Some(&["gently.tool_input"]))?
                .is_empty()
        {
            tool_rows.push(row);
        }
    }
    client
        .resolve_rows_for_fields(
            &mut tool_rows,
            RawMode::Resolve,
            Some(&["gently.tool_input"]),
        )
        .await?;
    let mut by_path: BTreeMap<String, (BTreeSet<&'static str>, BTreeSet<String>, u64)> =
        BTreeMap::new();
    for row in &tool_rows {
        for (path, action, tool) in extract_span_files(row) {
            let entry = by_path.entry(path).or_default();
            entry.0.insert(action);
            entry.1.insert(tool);
            entry.2 += 1;
        }
    }
    zeroize_rows(&mut tool_rows);
    let files: Vec<Value> = by_path
        .into_iter()
        .map(|(path, (actions, tools, count))| {
            json!({
                "path": path,
                "actions": actions.into_iter().collect::<Vec<_>>(),
                "tools": tools.into_iter().collect::<Vec<_>>(),
                "count": count,
            })
        })
        .collect();
    Ok(json!({
        "trace_id": trace_id,
        "turn_id": turn_id,
        "total_files": files.len(),
        "files": files,
    }))
}

pub async fn compare_turns(
    client: &QueryClient,
    trace_id: &str,
    turn_a: &str,
    turn_b: &str,
) -> Result<Value> {
    let turns = client
        .turns(
            trace_id,
            &TurnFilters {
                order: Some("start_asc".into()),
                limit: Some(1000),
                ..Default::default()
            },
        )
        .await?;
    let a = turns
        .iter()
        .find(|t| t.turn_id == turn_a)
        .ok_or(ExploreError::TurnNotFound)?;
    let b = turns
        .iter()
        .find(|t| t.turn_id == turn_b)
        .ok_or(ExploreError::TurnNotFound)?;
    let stats_a = client
        .stats(&StatsFilters {
            trace_id: Some(trace_id.to_string()),
            turn_id: Some(turn_a.to_string()),
        })
        .await?;
    let stats_b = client
        .stats(&StatsFilters {
            trace_id: Some(trace_id.to_string()),
            turn_id: Some(turn_b.to_string()),
        })
        .await?;
    let dur_a = duration_ms(a.start.as_deref(), a.end.as_deref());
    let dur_b = duration_ms(b.start.as_deref(), b.end.as_deref());
    let mut tool_names = BTreeSet::new();
    let map_a: BTreeMap<String, i64> = stats_a
        .iter()
        .filter_map(|s| s.tool_name.clone().map(|n| (n, s.span_count)))
        .collect();
    let map_b: BTreeMap<String, i64> = stats_b
        .iter()
        .filter_map(|s| s.tool_name.clone().map(|n| (n, s.span_count)))
        .collect();
    tool_names.extend(map_a.keys().cloned());
    tool_names.extend(map_b.keys().cloned());
    let tool_diff: Vec<Value> = tool_names
        .into_iter()
        .map(|tool| {
            let ca = map_a.get(&tool).copied().unwrap_or(0);
            let cb = map_b.get(&tool).copied().unwrap_or(0);
            json!({ "tool": tool, "a": ca, "b": cb, "delta": i128::from(cb) - i128::from(ca) })
        })
        .collect();
    let usage_delta = match (&a.usage, &b.usage) {
        (Some(ua), Some(ub)) => Some(json!({
            "calls": i128::from(ub.calls) - i128::from(ua.calls),
            "input_tokens": i128::from(ub.input_tokens) - i128::from(ua.input_tokens),
            "cache_read_tokens": i128::from(ub.cache_read_tokens) - i128::from(ua.cache_read_tokens),
            "cache_write_tokens": i128::from(ub.cache_write_tokens) - i128::from(ua.cache_write_tokens),
            "output_tokens": i128::from(ub.output_tokens) - i128::from(ua.output_tokens),
            "prompt_tokens_max": i128::from(ub.prompt_tokens_max) - i128::from(ua.prompt_tokens_max),
        })),
        _ => None,
    };
    Ok(json!({
        "trace_id": trace_id,
        "turn_a": { "turn_id": a.turn_id, "ordinal": a.ordinal, "duration_ms": dur_a, "span_count": a.span_count, "tool_count": a.tool_count, "error_count": a.error_count, "usage": a.usage },
        "turn_b": { "turn_id": b.turn_id, "ordinal": b.ordinal, "duration_ms": dur_b, "span_count": b.span_count, "tool_count": b.tool_count, "error_count": b.error_count, "usage": b.usage },
        "delta": {
            "duration_ms": dur_a.zip(dur_b).map(|(x, y)| y - x),
            "span_count": i128::from(b.span_count) - i128::from(a.span_count),
            "tool_count": i128::from(b.tool_count.unwrap_or(0)) - i128::from(a.tool_count.unwrap_or(0)),
            "error_count": i128::from(b.error_count.unwrap_or(0)) - i128::from(a.error_count.unwrap_or(0)),
            "usage": usage_delta,
        },
        "tool_diff": tool_diff,
    }))
}

pub struct ContentSearchRequest {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub trace_id: Option<String>,
    pub session_id: Option<String>,
    pub harness: Option<String>,
    pub cwd: Option<String>,
    pub tool_name: Option<String>,
    pub tool_category: Option<String>,
    pub status: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: usize,
    pub max_spans: u32,
}

enum Matcher {
    LiteralCaseSensitive(String),
    Regex(Regex),
}

impl Matcher {
    fn build(query: &str, is_regex: bool, case_sensitive: bool) -> Result<Self> {
        let q = query.trim();
        if q.is_empty() {
            return Err(ExploreError::EmptyQuery.into());
        }
        if is_regex {
            anyhow::ensure!(q.len() <= MAX_REGEX_BYTES, ExploreError::InvalidRegex);
            let re = RegexBuilder::new(q)
                .case_insensitive(!case_sensitive)
                .size_limit(2 * 1024 * 1024)
                .build()
                .map_err(|_| ExploreError::InvalidRegex)?;
            Ok(Self::Regex(re))
        } else if case_sensitive {
            Ok(Self::LiteralCaseSensitive(q.to_string()))
        } else {
            let re = RegexBuilder::new(&regex::escape(q))
                .case_insensitive(true)
                .size_limit(2 * 1024 * 1024)
                .build()
                .map_err(|_| ExploreError::InvalidRegex)?;
            Ok(Self::Regex(re))
        }
    }

    fn find_snippet(&self, haystack: &str) -> Option<String> {
        let (start_byte, end_byte) = match self {
            Self::Regex(re) => {
                let m = re.find(haystack)?;
                (m.start(), m.end())
            }
            Self::LiteralCaseSensitive(needle) => {
                let pos = haystack.find(needle.as_str())?;
                (pos, pos + needle.len())
            }
        };
        Some(extract_centered_snippet(haystack, start_byte, end_byte))
    }
}

fn sanitize_snippet_controls(input: &str) -> String {
    crate::terminal::sanitize_terminal_text(input)
}

fn extract_centered_snippet(text: &str, start_byte: usize, end_byte: usize) -> String {
    let half = MAX_SNIPPET_CHARS / 2;
    let prefix = &text[..start_byte];
    let mut before_start = start_byte;
    let mut take_before = 0usize;
    for (idx, _) in prefix.char_indices().rev().take(half) {
        before_start = idx;
        take_before += 1;
    }
    let has_more_before = before_start > 0;
    let match_str = &text[start_byte..end_byte];
    let mut match_preview = zeroize::Zeroizing::new(truncate_preview(match_str, half));
    let remaining = MAX_SNIPPET_CHARS.saturating_sub(take_before + match_preview.chars().count());
    let suffix = &text[end_byte..];
    let (after_end, has_more_after) = match suffix.char_indices().nth(remaining) {
        Some((off, _)) => (end_byte + off, true),
        None => (text.len(), false),
    };

    let mut snippet = zeroize::Zeroizing::new(String::new());
    if has_more_before {
        snippet.push('…');
    }
    snippet.push_str(&text[before_start..start_byte]);
    snippet.push_str(&match_preview);
    snippet.push_str(&text[end_byte..after_end]);
    if has_more_after {
        snippet.push('…');
    }
    match_preview.zeroize();
    let sanitized = sanitize_snippet_controls(&snippet);
    snippet.zeroize();
    sanitized
}

pub(crate) async fn collect_candidate_spans(
    client: &QueryClient,
    req: &ContentSearchRequest,
    max_spans: u32,
) -> Result<Vec<SpanRow>> {
    // Always gather metadata rows first so multi-trace queries can batch raw
    // decryption into a single reader prompt instead of one per trace.
    let cwd_filter = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut candidate_rows = Vec::new();
    if let Some(cwd) = cwd_filter.filter(|_| req.trace_id.is_none()) {
        let matching_traces = client
            .traces(&TraceFilters {
                cwd: Some(cwd.to_string()),
                session_id: req.session_id.clone(),
                harness: req.harness.clone(),
                since: req.since.clone(),
                until: req.until.clone(),
                limit: Some(25),
                order: Some("last_activity_desc".into()),
                ..Default::default()
            })
            .await?;
        let mut remaining = max_spans;
        for t in matching_traces {
            if remaining == 0 {
                break;
            }
            let rows = client
                .spans(
                    &SpanFilters {
                        trace_id: Some(t.trace_id),
                        session_id: req.session_id.clone(),
                        harness: req.harness.clone(),
                        tool_name: req.tool_name.clone(),
                        tool_category: req.tool_category.clone(),
                        status: req.status.clone(),
                        since: req.since.clone(),
                        until: req.until.clone(),
                        limit: Some(remaining),
                        order: Some("start_desc".into()),
                        ..Default::default()
                    },
                    RawMode::Metadata,
                )
                .await?;
            remaining = remaining.saturating_sub(rows.len() as u32);
            candidate_rows.extend(rows);
        }
    } else {
        candidate_rows = client
            .spans(
                &SpanFilters {
                    trace_id: req.trace_id.clone(),
                    session_id: req.session_id.clone(),
                    harness: req.harness.clone(),
                    tool_name: req.tool_name.clone(),
                    tool_category: req.tool_category.clone(),
                    status: req.status.clone(),
                    since: req.since.clone(),
                    until: req.until.clone(),
                    limit: Some(max_spans),
                    order: Some("start_desc".into()),
                    ..Default::default()
                },
                RawMode::Metadata,
            )
            .await?;
        if let Some(cwd_sub) = cwd_filter {
            let needle = cwd_sub.to_ascii_lowercase();
            candidate_rows.retain(|row| {
                row.resource_attr("gently.cwd")
                    .is_some_and(|c| c.to_ascii_lowercase().contains(&needle))
            });
        }
    }
    candidate_rows.retain(|row| !is_telemetry_plumbing(&row.name));
    Ok(candidate_rows)
}

/// Bounded local decrypt-and-grep over matching spans (raw values stay encrypted on the collector).
pub async fn search_content_live(
    client: &QueryClient,
    req: &ContentSearchRequest,
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let matcher = Matcher::build(&req.query, req.regex, req.case_sensitive)?;
    let limit = req.limit.clamp(1, 100);
    let max_spans = req.max_spans.clamp(1, MAX_SEARCH_SPANS);
    let mut candidate_rows = collect_candidate_spans(client, req, max_spans).await?;
    client
        .resolve_rows(&mut candidate_rows, RawMode::Resolve)
        .await?;

    let scanned = candidate_rows.len();
    let matches = scan_resolved_rows(&candidate_rows, &matcher, limit);
    zeroize_rows(&mut candidate_rows);

    Ok(json!({
        "mode": if req.regex { "regex" } else { "literal" },
        "source": "live",
        "query": req.query,
        "spans_scanned": scanned,
        "match_count": matches.len(),
        "matches": matches,
    }))
}

/// Search multiple literal/regex queries against one shared batch decrypt in RAM.
pub async fn search_content_live_batch(
    client: &QueryClient,
    req: &ContentSearchRequest,
    queries: &[String],
) -> Result<Value> {
    client.check_raw(RawMode::Resolve)?;
    let mut matchers = Vec::with_capacity(queries.len());
    for q in queries {
        let trimmed = validate_search_query(q)?;
        matchers.push((
            trimmed.clone(),
            Matcher::build(&trimmed, req.regex, req.case_sensitive)?,
        ));
    }
    let limit = req.limit.clamp(1, 100);
    let max_spans = req.max_spans.clamp(1, MAX_SEARCH_SPANS);
    let mut candidate_rows = collect_candidate_spans(client, req, max_spans).await?;
    client
        .resolve_rows(&mut candidate_rows, RawMode::Resolve)
        .await?;

    let scanned = candidate_rows.len();
    let results: Vec<Value> = matchers
        .iter()
        .map(|(q, matcher)| {
            let matches = scan_resolved_rows(&candidate_rows, matcher, limit);
            json!({
                "query": q,
                "match_count": matches.len(),
                "matches": matches,
            })
        })
        .collect();
    zeroize_rows(&mut candidate_rows);

    Ok(json!({
        "mode": if req.regex { "regex" } else { "literal" },
        "source": "live",
        "spans_scanned": scanned,
        "query_count": results.len(),
        "results": results,
    }))
}

fn scan_resolved_rows(candidate_rows: &[SpanRow], matcher: &Matcher, limit: usize) -> Vec<Value> {
    let mut matches = Vec::new();
    for row in candidate_rows {
        if matches.len() >= limit {
            break;
        }
        let attrs = decode_otlp_kv(row.attrs_json.as_deref());
        for (key, val) in &attrs {
            let Some(text) = val.as_str() else {
                continue;
            };
            if let Some(snippet) = matcher.find_snippet(text) {
                matches.push(json!({
                    "trace_id": row.trace_id,
                    "session_id": row.session_id,
                    "turn_id": row.turn_id,
                    "span_id": row.span_id,
                    "harness": row.harness,
                    "name": row.name,
                    "tool_name": row.tool_name,
                    "tool_category": row.tool_name.as_deref().map(tool_category),
                    "cwd": row.resource_attr("gently.cwd"),
                    "start_iso": format_iso_utc(&row.start_unix_nano),
                    "field": key,
                    "snippet": snippet,
                }));
                break; // at most one snippet per span for diversity
            }
        }
    }
    matches
}

fn compare_nanos(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Extract allowlisted public span metadata for direct metadata search.
/// Never reads prohibited raw fields or file paths.
pub fn extract_public_span_metadata(row: &SpanRow, fallback_cwd: Option<&str>) -> String {
    let mut parts = Vec::new();
    let mut push_nonempty = |val: &str| {
        if !val.is_empty() {
            parts.push(val.to_string());
        }
    };
    push_nonempty(&row.name);
    if let Some(tool) = &row.tool_name {
        push_nonempty(tool);
        push_nonempty(tool_category(tool));
    }
    if let Some(cwd) = row.resource_attr("gently.cwd").as_deref().or(fallback_cwd) {
        push_nonempty(cwd);
    }
    if let Some(harness) = &row.harness {
        push_nonempty(harness);
    }
    if let Some(session_id) = &row.session_id {
        push_nonempty(session_id);
    }
    if let Some(turn_id) = &row.turn_id {
        push_nonempty(turn_id);
    }
    push_nonempty(status_label(row.status));

    let attrs = decode_otlp_kv(row.attrs_json.as_deref());
    for key in [
        "gently.model",
        "gently.error_type",
        "gently.mcp_server",
        "gently.agent_type",
        "gently.agent_id",
        "gently.event",
        "gently.termination_reason",
        "gently.turn_trigger",
        "gently.source",
        "gently.trigger",
        "gently.permission_mode",
        "gently.settled_by",
        "gently.effort",
    ] {
        if let Some(s) = attrs
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(s.to_string());
        }
    }
    if let Some(reason) = attrs.get("gently.reason").and_then(Value::as_str) {
        if matches!(
            reason,
            "clear"
                | "logout"
                | "prompt_input_exit"
                | "bypass_permissions_disabled"
                | "other"
                | "exit"
                | "shutdown"
        ) {
            parts.push(reason.to_string());
        }
    }
    parts.join("\n")
}

/// Match already-fetched metadata rows locally against public span metadata only.
pub fn search_span_metadata_live(
    rows: &[SpanRow],
    query: &str,
    regex: bool,
    case_sensitive: bool,
    limit: usize,
) -> Result<Value> {
    let matcher = Matcher::build(query, regex, case_sensitive)?;
    let mut matches = Vec::new();
    for row in rows {
        for blob in [row.attrs_json.as_deref(), row.resource_json.as_deref()]
            .into_iter()
            .flatten()
        {
            crate::query_client::validate_public_attributes(blob)?;
        }
        if matches.len() >= limit.clamp(1, 100) {
            break;
        }
        let haystack = extract_public_span_metadata(row, None);
        if let Some(snippet) = matcher.find_snippet(&haystack) {
            matches.push(json!({
                "trace_id": row.trace_id,
                "session_id": row.session_id,
                "turn_id": row.turn_id,
                "span_id": row.span_id,
                "harness": row.harness,
                "name": row.name,
                "tool_name": row.tool_name,
                "tool_category": row.tool_name.as_deref().map(tool_category),
                "status": status_label(row.status),
                "status_code": row.status,
                "cwd": row.resource_attr("gently.cwd"),
                "start_iso": format_iso_utc(&row.start_unix_nano),
                "snippet": snippet,
            }));
        }
    }
    Ok(json!({
        "indexed": false,
        "scope": "span_metadata_only",
        "source": "live_span_metadata",
        "query": query,
        "spans_scanned": rows.len(),
        "match_count": matches.len(),
        "matches": matches,
    }))
}

/// Bounded live search over public span metadata (no raw decryption key needed).
pub async fn search_span_metadata_for_request(
    client: &QueryClient,
    req: &ContentSearchRequest,
) -> Result<Value> {
    let max_spans = req.max_spans.clamp(1, MAX_SEARCH_SPANS);
    let rows = collect_candidate_spans(client, req, max_spans).await?;
    search_span_metadata_live(&rows, &req.query, req.regex, req.case_sensitive, req.limit)
}

/// Ensure a tool_category string is valid before sending it onward.
pub fn validate_tool_category(raw: &str) -> Result<()> {
    const ALLOWED: &[&str] = &[
        "shell",
        "file_read",
        "file_write",
        "search",
        "subagent",
        "web",
        "mcp",
    ];
    let items: Vec<_> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    anyhow::ensure!(
        !items.is_empty()
            && items
                .iter()
                .all(|c| ALLOWED.contains(&c.to_ascii_lowercase().as_str())),
        ExploreError::InvalidToolCategory
    );
    Ok(())
}

/// Convert `ExploreError` or context into an owned error suitable for CLI display.
pub fn validate_search_query(query: &str) -> Result<String> {
    let trimmed = query.trim();
    anyhow::ensure!(!trimmed.is_empty(), ExploreError::EmptyQuery);
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_bounds_parse_nanos_relative_iso_dates_and_timestamps() {
        let now: u128 = 1_765_300_000_000_000_000;
        assert_eq!(
            parse_time_bound("1700000000000000000", false, now).unwrap(),
            "1700000000000000000"
        );
        assert_eq!(
            parse_time_bound("2h", false, now).unwrap(),
            (now - 7200 * NANOS_PER_SEC).to_string()
        );
        assert_eq!(
            parse_time_bound("7d", false, now).unwrap(),
            (now - 7 * 86_400 * NANOS_PER_SEC).to_string()
        );
        // 2026-12-09T00:00:00Z
        let start = parse_time_bound("2026-12-09", false, now).unwrap();
        let end = parse_time_bound("2026-12-09", true, now).unwrap();
        assert_eq!(format_iso_utc(&start).unwrap(), "2026-12-09T00:00:00.000Z");
        assert_eq!(format_iso_utc(&end).unwrap(), "2026-12-09T23:59:59.999Z");
        let ts = parse_time_bound("2026-12-09T17:30:15.25Z", false, now).unwrap();
        assert_eq!(format_iso_utc(&ts).unwrap(), "2026-12-09T17:30:15.250Z");
        let tz = parse_time_bound("2026-12-09T19:30:15+02:00", false, now).unwrap();
        assert_eq!(format_iso_utc(&tz).unwrap(), "2026-12-09T17:30:15.000Z");
        assert!(parse_time_bound("not-a-date", false, now).is_err());
        assert!(parse_time_bound("2026-02-30", false, now).is_err());
    }

    #[test]
    fn turn_ordinal_supports_positive_and_negative_selection() {
        let mk = |id: &str, ord: i64| TurnSummary {
            turn_id: id.into(),
            turn_span_id: None,
            name: None,
            parent_span_id: None,
            ordinal: Some(ord),
            start: None,
            end: None,
            span_count: 1,
            tool_count: Some(0),
            error_count: Some(0),
            prompt_bytes: None,
            usage: None,
        };
        let turns = vec![mk("t-a", 1), mk("t-b", 2), mk("t-c", 3)];
        assert_eq!(select_turn_by_ordinal(&turns, 1).unwrap(), "t-a");
        assert_eq!(select_turn_by_ordinal(&turns, 3).unwrap(), "t-c");
        assert_eq!(select_turn_by_ordinal(&turns, -1).unwrap(), "t-c");
        assert_eq!(select_turn_by_ordinal(&turns, -2).unwrap(), "t-b");
        assert!(select_turn_by_ordinal(&turns, 0).is_err());
        assert!(select_turn_by_ordinal(&turns, -4).is_err());
    }

    #[test]
    fn compact_span_decodes_otlp_attrs_and_classifies_tools() {
        let row = SpanRow {
            span_id: "s1".into(),
            trace_id: "t1".into(),
            parent_span_id: None,
            name: "tool:edit_file".into(),
            kind: 1,
            start_unix_nano: "1700000000000000000".into(),
            end_unix_nano: Some("1700000000250000000".into()),
            status: 0,
            session_id: Some("sess".into()),
            harness: Some("antigravity".into()),
            tool_name: Some("edit_file".into()),
            tool_use_id: None,
            turn_id: Some("turn-1".into()),
            resource_json: Some(r#"[{"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}]"#.into()),
            attrs_json: Some(r#"[{"key":"gently.tool_input","value":{"stringValue":"{\"Path\":\"/repo/gently/src/lib.rs\"}"}}]"#.into()),
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
        };
        let compact = compact_span(&row);
        assert_eq!(compact["tool_category"], "file_write");
        assert_eq!(compact["duration_ms"], 250.0);
        assert_eq!(compact["resource"]["gently.cwd"], "/repo/gently");
        let files = extract_span_files(&row);
        assert_eq!(
            files,
            vec![(
                "/repo/gently/src/lib.rs".into(),
                "write",
                "edit_file".into()
            )]
        );
    }

    #[test]
    fn matcher_handles_case_insensitive_literal_and_regex_snippets() {
        let m = Matcher::build("curve25519", false, false).unwrap();
        let snip = m
            .find_snippet("Upgraded CURVE25519-dalek from 4.1.3 to 5.1.0")
            .unwrap();
        assert!(snip.contains("CURVE25519"));
        let r = Matcher::build(r"RUSTSEC-\d{4}-\d{4}", true, true).unwrap();
        assert!(r
            .find_snippet("Fixed RUSTSEC-2026-0620 cleanly")
            .unwrap()
            .contains("RUSTSEC-2026-0620"));
    }

    #[tokio::test]
    async fn explore_raw_helpers_minimize_decryption_scope_and_batch_cwd_search() {
        use gently_raw::{Manifest, OwnerKey, RawContext, Recipient, TrustPin, VerifiedManifest};
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };

        let dir = tempfile::tempdir().unwrap();
        let identity = gently_raw::generate_device_identity();
        let id_path = dir.path().join("reader.age");
        std::fs::write(
            &id_path,
            age::secrecy::ExposeSecret::expose_secret(&identity.to_string()),
        )
        .unwrap();

        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "k1".into(),
                recipient: identity.to_public().to_string(),
            }],
        };
        let pin = TrustPin {
            tenant_id: "personal".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&manifest).unwrap(),
        };
        let verified =
            VerifiedManifest::verify(&gently_raw::sign_manifest(manifest, &owner).unwrap(), &pin)
                .unwrap();

        let seal_for = |raw_ref: &str, sess: &str, field: &str, val: &str, span_id: &str| {
            serde_json::to_string(
                &gently_raw::seal(
                    &verified,
                    RawContext {
                        tenant_id: "personal".into(),
                        device_id: "writer".into(),
                        key_epoch: 1,
                        raw_ref: raw_ref.into(),
                        session_id: sess.into(),
                        harness: "codex".into(),
                        event: "PostToolUse".into(),
                    },
                    BTreeMap::from([(field.into(), val.into())]),
                    BTreeMap::from([(field.into(), vec![span_id.into()])]),
                )
                .unwrap(),
            )
            .unwrap()
        };

        let r_prompt = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let r_in = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let r_out = "cccccccccccccccccccccccccccccccc";
        let r_t2 = "dddddddddddddddddddddddddddddddd";
        let mut raw_map = std::collections::HashMap::new();
        raw_map.insert(
            r_prompt,
            seal_for(r_prompt, "s1", "gently.prompt", "needle prompt", "sp-p"),
        );
        raw_map.insert(
            r_in,
            seal_for(
                r_in,
                "s1",
                "gently.tool_input",
                r#"{"file_path":"/repo/a.rs"}"#,
                "sp-tool",
            ),
        );
        raw_map.insert(
            r_out,
            seal_for(
                r_out,
                "s1",
                "gently.tool_response",
                "ignored resp",
                "sp-tool",
            ),
        );
        raw_map.insert(
            r_t2,
            seal_for(r_t2, "s2", "gently.prompt", "second trace needle", "sp-2"),
        );

        let res_json = json!([
            {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
            {"key":"gently.device_id","value":{"stringValue":"writer"}},
            {"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}
        ])
        .to_string();
        let trace1_rows = json!({
            "rows": [
                {
                    "span_id": "sp-p", "trace_id": "tr-1", "parent_span_id": null, "name": "turn:1",
                    "kind": 1, "start_unix_nano": "100", "end_unix_nano": "200", "status": 1,
                    "session_id": "s1", "harness": "codex", "tool_name": null, "tool_use_id": null,
                    "turn_id": "t1", "resource_json": res_json,
                    "attrs_json": json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":r_prompt}}]).to_string()
                },
                {
                    "span_id": "sp-tool", "trace_id": "tr-1", "parent_span_id": "sp-p", "name": "tool:Read",
                    "kind": 3, "start_unix_nano": "150", "end_unix_nano": "160", "status": 1,
                    "session_id": "s1", "harness": "codex", "tool_name": "Read", "tool_use_id": "tu-1",
                    "turn_id": "t1", "resource_json": res_json,
                    "attrs_json": json!([
                        {"key":"gently.tool_input.raw_ref","value":{"stringValue":r_in}},
                        {"key":"gently.tool_response.raw_ref","value":{"stringValue":r_out}}
                    ]).to_string()
                },
                {
                    "span_id": "sp-tail", "trace_id": "tr-1", "parent_span_id": "sp-p", "name": "Stop",
                    "kind": 1, "start_unix_nano": "190", "end_unix_nano": "200", "status": 1,
                    "session_id": "s1", "harness": "codex", "tool_name": null, "tool_use_id": null,
                    "turn_id": "t1", "resource_json": res_json, "attrs_json": "[]"
                }
            ],
            "next_cursor": null,
            "complete": true
        })
        .to_string();
        let trace2_rows = json!([{
            "span_id": "sp-2", "trace_id": "tr-2", "parent_span_id": null, "name": "turn:1",
            "kind": 1, "start_unix_nano": "300", "end_unix_nano": "400", "status": 1,
            "session_id": "s2", "harness": "codex", "tool_name": null, "tool_use_id": null,
            "turn_id": "t2", "resource_json": res_json,
            "attrs_json": json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":r_t2}}]).to_string()
        }])
        .to_string();
        let traces_json = json!([
            {"trace_id":"tr-1","session_id":"s1","harness":"codex","cwd":"/repo/gently","span_count":3},
            {"trace_id":"tr-2","session_id":"s2","harness":"codex","cwd":"/repo/gently","span_count":1}
        ])
        .to_string();

        let trace1_rows_list = serde_json::to_string(
            serde_json::from_str::<serde_json::Value>(&trace1_rows).unwrap()["rows"]
                .as_array()
                .unwrap(),
        )
        .unwrap();
        let fetched_refs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let fetched_srv = fetched_refs.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let raw_requests = Arc::new(AtomicUsize::new(0));
        let raw_req_srv = raw_requests.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..32 {
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut hdr = String::new();
                while reader.read_line(&mut hdr).unwrap_or(0) > 0 && hdr != "\r\n" {
                    hdr.clear();
                }
                if req_line.contains("/stop") {
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                    break;
                }
                let body = if let Some(rest) = req_line.split("/v1/raw-values/").nth(1) {
                    let r = rest.split(['?', ' ']).next().unwrap();
                    raw_req_srv.fetch_add(1, Ordering::Relaxed);
                    fetched_srv.lock().unwrap().push(r.to_string());
                    raw_map.get(r).cloned().unwrap()
                } else if req_line.contains("op=traces") {
                    traces_json.clone()
                } else if req_line.contains("op=trace") {
                    trace1_rows.clone()
                } else if req_line.contains("op=spans") && req_line.contains("trace_id=tr-1") {
                    trace1_rows_list.clone()
                } else if req_line.contains("op=spans") && req_line.contains("trace_id=tr-2") {
                    trace2_rows.clone()
                } else {
                    json!([]).to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let cfg = crate::config::Config {
            collector_url: base.clone(),
            token: "t".into(),
            read_token: String::new(),
            state_dir,
            prefer_quic: false,
            export_batch: 64,
            export_timeout_secs: 5,
            query_timeout_secs: 5,
            stale_export_warning_hours: 0,
            capture_raw_values: false,
            capture_usage: false,
            tenant_id: "personal".into(),
            device_id: "writer".into(),
            sync_raw_values: false,
            resolve_raw_values: true,
            raw_manifest: None,
            raw_trust: None,
            raw_identity: Some(id_path),
            semantic_socket: None,
            semantic_url: None,
        };
        let client = QueryClient::new(&cfg).unwrap();

        // 1. get_span_context(window=0, raw=1) fetches ONLY sp-tail (no raw refs), not sp-p or sp-tool!
        let ctx = get_span_context(&client, "tr-1", "sp-tail", 0, RawMode::Resolve)
            .await
            .unwrap();
        assert_eq!(ctx["span"]["span_id"], "sp-tail");
        assert!(fetched_refs.lock().unwrap().is_empty());

        // 2. files_touched fetches ONLY gently.tool_input (r_in), NOT r_prompt or r_out!
        let ft = files_touched(&client, "tr-1", None).await.unwrap();
        assert_eq!(ft["total_files"], 1);
        assert_eq!(ft["files"][0]["path"], "/repo/a.rs");
        assert_eq!(fetched_refs.lock().unwrap().as_slice(), &[r_in.to_string()]);

        // 3. search_content_live with cwd scans multiple traces and finds hit cleanly.
        let search = search_content_live(
            &client,
            &ContentSearchRequest {
                query: "second trace needle".into(),
                regex: false,
                case_sensitive: false,
                trace_id: None,
                session_id: None,
                harness: None,
                cwd: Some("gently".into()),
                tool_name: None,
                tool_category: None,
                status: None,
                since: None,
                until: None,
                limit: 10,
                max_spans: 50,
            },
        )
        .await
        .unwrap();
        assert_eq!(search["match_count"], 1);
        assert_eq!(search["matches"][0]["trace_id"], "tr-2");

        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(base.trim_start_matches("http://")).map(|mut s| {
            let _ = write!(s, "GET /stop HTTP/1.1\r\nHost: localhost\r\n\r\n");
        });
        let _ = handle.join();
    }

    #[test]
    fn time_bounds_reject_non_ascii_and_bad_tz_without_panic_and_matcher_handles_unicode_expansion()
    {
        let now: u128 = 1_765_300_000_000_000_000;
        for bad in [
            "é",
            "7日",
            "2025-01-01T12:00:00+-5:-9",
            "2025-01-01T12:00:00+é:00",
        ] {
            assert!(
                parse_time_bound(bad, false, now).is_err(),
                "expected err for {bad}"
            );
        }
        let m = Matcher::build("needle", false, false).unwrap();
        // U+0130 ('İ') expands to two chars on to_lowercase(); snippet extraction must not panic or shift.
        let snip = m
            .find_snippet("prefix \u{0130}\u{0130}\u{0130} NEEDLE suffix")
            .unwrap();
        assert!(snip.contains("NEEDLE"));
    }

    #[test]
    fn resolve_trace_id_accepts_uuid_session_id_and_compare_turns_uses_i128_deltas() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.contains("op=traces") {
                    serde_json::to_vec(&json!([{
                        "trace_id": "tr-uuid-resolved",
                        "session_id": "12345678-1234-5678-9abc-123456789abc",
                        "span_count": 2
                    }]))
                    .unwrap()
                } else if first.contains("op=turns") {
                    serde_json::to_vec(&json!([
                        {
                            "turn_id": "t1",
                            "ordinal": 1,
                            "span_count": 1,
                            "start": "1000000",
                            "end": "2000000",
                            "usage": {
                                "calls": 1,
                                "input_tokens": 0,
                                "cache_read_tokens": 0,
                                "cache_write_tokens": 0,
                                "output_tokens": 0,
                                "reasoning_tokens": 0,
                                "prompt_tokens_max": 0
                            }
                        },
                        {
                            "turn_id": "t2",
                            "ordinal": 2,
                            "span_count": 2,
                            "start": "2000000",
                            "end": "3000000",
                            "usage": {
                                "calls": 2,
                                "input_tokens": 10_000_000_000_000u64,
                                "cache_read_tokens": 0,
                                "cache_write_tokens": 0,
                                "output_tokens": 5_000_000_000_000u64,
                                "reasoning_tokens": 0,
                                "prompt_tokens_max": 10_000_000_000_000u64
                            }
                        }
                    ]))
                    .unwrap()
                } else {
                    b"[]".to_vec()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let cfg = crate::config::Config {
            collector_url: format!("http://{addr}"),
            token: String::new(),
            read_token: "t".into(),
            state_dir,
            prefer_quic: false,
            export_batch: 64,
            export_timeout_secs: 5,
            query_timeout_secs: 5,
            stale_export_warning_hours: 0,
            capture_raw_values: false,
            capture_usage: false,
            tenant_id: "personal".into(),
            device_id: "writer".into(),
            sync_raw_values: false,
            resolve_raw_values: false,
            raw_manifest: None,
            raw_trust: None,
            raw_identity: None,
            semantic_socket: None,
            semantic_url: None,
        };
        let client = QueryClient::new(&cfg).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tid = resolve_trace_id(&client, Some("12345678-1234-5678-9abc-123456789abc"), None)
                .await
                .unwrap();
            assert_eq!(tid, "tr-uuid-resolved");
            let cmp = compare_turns(&client, &tid, "t1", "t2").await.unwrap();
            assert_eq!(cmp["delta"]["usage"]["input_tokens"], 10_000_000_000_000u64);
        });

        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        let _ = handle.join();
    }

    #[test]
    fn parse_time_bound_and_format_iso_enforce_i64_nano_range() {
        assert!(parse_time_bound("9223372036854775807", false, 0).is_ok());
        assert!(parse_time_bound("9999999999999999999", false, 0).is_err());
        assert!(parse_time_bound("2300-01-01", false, 0).is_err());
        assert!(parse_time_bound("2300-01-01T00:00:00Z", true, 0).is_err());
        assert!(format_iso_utc(&u128::MAX.to_string()).is_none());
    }
}
