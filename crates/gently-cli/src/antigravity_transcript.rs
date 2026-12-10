//! Bounded read-only reader for Antigravity JSONL transcripts (`transcript.jsonl`
//! and `transcript_full.jsonl`) used during `gently hook` at turn boundaries.
//!
//! Security invariants:
//! - Strictly read-only, bounded tail reads (never logs transcript contents).
//! - Validates absolute `.jsonl` file paths and zeroes intermediate buffers on drop.

use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

const MAX_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FULL_TAIL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
struct TranscriptRecord {
    typ: String,
    step_index: Option<u64>,
    content: Zeroizing<String>,
    truncated_content: bool,
}

impl Drop for TranscriptRecord {
    fn drop(&mut self) {
        self.typ.zeroize();
    }
}

fn validate_jsonl_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "jsonl")
}

fn read_tail_records(path: &Path, max_bytes: u64) -> Option<Vec<TranscriptRecord>> {
    if !validate_jsonl_path(path) {
        return None;
    }
    let mut file = crate::local_raw::open_regular_owned_file(path).ok()?;
    let len = file.metadata().ok()?.len();
    let seek_pos = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(seek_pos)).ok()?;

    let mut raw = Zeroizing::new(Vec::new());
    file.take(max_bytes).read_to_end(&mut raw).ok()?;
    let slice = if seek_pos > 0 {
        // When seeking mid-file, skip past the first newline on raw bytes so
        // seeking mid-UTF-8 codepoint never invalidates the trailing buffer.
        let pos = raw.iter().position(|&b| b == b'\n')?;
        &raw[pos + 1..]
    } else {
        &raw[..]
    };
    let text = Zeroizing::new(String::from_utf8_lossy(slice).into_owned());
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(typ) = val.get("type").and_then(Value::as_str).map(str::to_owned) else {
            crate::local_raw::zeroize_json_value(&mut val);
            continue;
        };
        let step_index = val.get("step_index").and_then(Value::as_u64);
        let content = val
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let truncated_content = val
            .get("truncated_fields")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|f| f.as_str() == Some("content")));
        crate::local_raw::zeroize_json_value(&mut val);
        out.push(TranscriptRecord {
            typ,
            step_index,
            content: Zeroizing::new(content),
            truncated_content,
        });
    }
    Some(out)
}

/// Detect whether an Antigravity `PreInvocation(0)` turn at `initial_num_steps`
/// was triggered by an internal/reactive notification (`SYSTEM_MESSAGE`) rather
/// than fresh user input (`USER_INPUT`), so stale `lastUserInput` is not attached.
pub fn is_continuation_wakeup(path: &Path, initial_num_steps: u64) -> Option<bool> {
    if initial_num_steps == 0 {
        return None;
    }
    let records = read_tail_records(path, MAX_TAIL_BYTES)?;
    let find_step = |step: u64| records.iter().rfind(|r| r.step_index == Some(step));
    let mut step = initial_num_steps - 1;
    for _ in 0..8 {
        let rec = find_step(step)?;
        match rec.typ.as_str() {
            "SYSTEM_MESSAGE" => return Some(true),
            "USER_INPUT" => return Some(false),
            "CHECKPOINT" | "METADATA" if step > 0 => {
                step -= 1;
            }
            _ => return None,
        }
    }
    None
}

/// Extract concatenated assistant `PLANNER_RESPONSE` text for the current turn.
/// When `min_step_index` (`initialNumSteps`) is provided, scans from that step
/// until the next `USER_INPUT` or `SYSTEM_MESSAGE`; otherwise scans after the last turn
/// boundary (`USER_INPUT` or `SYSTEM_MESSAGE`). Automatically resolves truncated content
/// via sibling `transcript_full.jsonl` when present.
pub fn extract_turn_assistant(
    path: &Path,
    min_step_index: Option<u64>,
) -> Option<Zeroizing<String>> {
    let records = read_tail_records(path, MAX_TAIL_BYTES)?;
    if records.is_empty() {
        return None;
    }

    let mut slice: Vec<&TranscriptRecord> = match min_step_index {
        Some(min_step) if records.iter().any(|r| r.step_index.is_some()) => {
            let mut collected = Vec::new();
            for rec in &records {
                let Some(step) = rec.step_index else {
                    continue;
                };
                if step < min_step {
                    continue;
                }
                if step > min_step && matches!(rec.typ.as_str(), "USER_INPUT" | "SYSTEM_MESSAGE") {
                    break;
                }
                collected.push(rec);
            }
            collected
        }
        _ => {
            let start = records
                .iter()
                .rposition(|r| matches!(r.typ.as_str(), "USER_INPUT" | "SYSTEM_MESSAGE"))
                .map_or(0, |idx| idx + 1);
            records[start..].iter().collect()
        }
    };

    if slice.is_empty() {
        return None;
    }

    let needs_full = slice
        .iter()
        .any(|r| r.typ == "PLANNER_RESPONSE" && r.truncated_content && r.step_index.is_some());
    let full_records = if needs_full
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "transcript.jsonl")
    {
        read_tail_records(
            &path.with_file_name("transcript_full.jsonl"),
            MAX_FULL_TAIL_BYTES,
        )
    } else {
        None
    };

    let mut full_by_step: HashMap<u64, &str> = HashMap::new();
    if let Some(full) = full_records.as_ref() {
        for rec in full {
            if rec.typ == "PLANNER_RESPONSE" && !rec.content.trim().is_empty() {
                if let Some(step) = rec.step_index {
                    full_by_step.insert(step, rec.content.as_str());
                }
            }
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    for rec in slice.drain(..) {
        if rec.typ != "PLANNER_RESPONSE" {
            continue;
        }
        let text = if rec.truncated_content {
            rec.step_index
                .and_then(|step| full_by_step.get(&step).copied())
                .unwrap_or_else(|| rec.content.as_str())
        } else {
            rec.content.as_str()
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(Zeroizing::new(parts.join("\n\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_wakeup_detects_system_message_and_user_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let lines = [
            serde_json::json!({"type":"USER_INPUT","step_index":10,"content":"real user question"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":11,"content":"initial answer"}),
            serde_json::json!({"type":"SYSTEM_MESSAGE","step_index":12,"content":"background task done"}),
            serde_json::json!({"type":"CHECKPOINT","step_index":13,"content":"summary"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":14,"content":"wakeup reply"}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, format!("{lines}\n")).unwrap();

        assert_eq!(is_continuation_wakeup(&path, 11), Some(false));
        assert_eq!(is_continuation_wakeup(&path, 13), Some(true));
        // CHECKPOINT at step 13 falls back to SYSTEM_MESSAGE at step 12.
        assert_eq!(is_continuation_wakeup(&path, 14), Some(true));
        assert_eq!(is_continuation_wakeup(&path, 0), None);
    }

    #[test]
    fn extract_turn_assistant_prefers_transcript_full_when_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let compact = dir.path().join("transcript.jsonl");
        let full = dir.path().join("transcript_full.jsonl");
        let compact_lines = [
            serde_json::json!({"type":"USER_INPUT","step_index":5,"content":"explain schema"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":6,"content":"","tool_calls":[{"name":"read_file"}]}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":7,"content":"Truncated...", "truncated_fields":["content"]}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let full_lines = [
            serde_json::json!({"type":"USER_INPUT","step_index":5,"content":"explain schema"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":7,"content":"Full detailed explanation of the SQLite schema migration."}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&compact, format!("{compact_lines}\n")).unwrap();
        std::fs::write(&full, format!("{full_lines}\n")).unwrap();

        let extracted = extract_turn_assistant(&compact, Some(6)).unwrap();
        assert_eq!(
            extracted.as_str(),
            "Full detailed explanation of the SQLite schema migration."
        );
        // Fallback when min_step_index is None uses latest boundary.
        let fallback = extract_turn_assistant(&compact, None).unwrap();
        assert_eq!(
            fallback.as_str(),
            "Full detailed explanation of the SQLite schema migration."
        );
    }

    #[test]
    fn rejects_relative_and_non_jsonl_paths() {
        assert_eq!(is_continuation_wakeup(Path::new("relative.jsonl"), 1), None);
        assert!(extract_turn_assistant(Path::new("/tmp/not_a_transcript.txt"), None).is_none());
    }

    #[test]
    fn read_tail_survives_seek_landing_mid_utf8_codepoint() {
        // Ensure a file larger than MAX_TAIL_BYTES with multi-byte UTF-8 right at
        // `len - MAX_TAIL_BYTES` skips past the partial first line cleanly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let pad_bytes = MAX_TAIL_BYTES as usize + 64;
        // Fill head with 4-byte emoji so `len - MAX_TAIL_BYTES` lands inside one.
        let head_content = "🚀".repeat(pad_bytes / 4 + 32);
        let rec1 = serde_json::json!({"type":"USER_INPUT","step_index":1,"content":head_content})
            .to_string();
        let rec2 =
            serde_json::json!({"type":"USER_INPUT","step_index":2,"content":"q2"}).to_string();
        let rec3 =
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":3,"content":"Tail reply ok"})
                .to_string();
        std::fs::write(&path, format!("{rec1}\n{rec2}\n{rec3}\n")).unwrap();

        let extracted = extract_turn_assistant(&path, Some(3)).unwrap();
        assert_eq!(extracted.as_str(), "Tail reply ok");
    }

    #[test]
    fn walks_multiple_metadata_steps_and_stops_at_system_message_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let lines = [
            serde_json::json!({"type":"SYSTEM_MESSAGE","step_index":10,"content":"timer"}),
            serde_json::json!({"type":"CHECKPOINT","step_index":11,"content":"summary"}),
            serde_json::json!({"type":"METADATA","step_index":12,"content":"meta"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":13,"content":"turn one reply"}),
            serde_json::json!({"type":"SYSTEM_MESSAGE","step_index":14,"content":"next wakeup"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","step_index":15,"content":"should not leak into turn one"}),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, format!("{lines}\n")).unwrap();

        assert_eq!(is_continuation_wakeup(&path, 13), Some(true));
        let extracted = extract_turn_assistant(&path, Some(13)).unwrap();
        assert_eq!(extracted.as_str(), "turn one reply");
    }
}
