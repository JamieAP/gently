//! Codex CLI hook adapter, checked against Codex 0.160.0 and 0.163.0.
//!
//! The command-input contract is documented at <https://learn.chatgpt.com/docs/hooks>
//! and versioned in `openai/codex`, tags `rust-v0.160.0` and `rust-v0.163.0`, under
//! `codex-rs/hooks/src/schema.rs` (identical agent fields in both). SessionEnd closes the session; Interrupt
//! closes the active main-agent turn without treating cancellation as failure.
//! Compaction hooks remain markers within their current turn.
//!
//! Normal turn/tool hooks inside a subagent keep the root session_id and carry
//! the current agent_id. SubagentStart/Stop instead identify the child whose
//! lifecycle is changing. Keep those two identities separate for parenting.
//! `agent_id` is the child's thread id (`hook_runtime.rs`, `sess.thread_id()`),
//! always sent together with `agent_type`, only for thread-spawned subagents.
//! Hooks from guardian (auto-review) threads are not emitted at all.
//!
//! Codex has no universal tool-success field or failure hook. In this release,
//! unified exec reports only output text through PostToolUse, even for nonzero
//! exits (`codex-rs/core/src/tools/context.rs`). MCP results carry their typed
//! isError flag. Classify those structured results; leave opaque status Unset.
//! Prompt and tool content is recorded only as a byte length.

use crate::hooks::{
    common_attrs, push_first_nonempty_str_length, push_first_str_length, push_observed_tool_attrs,
    push_value_length, settle, str_field, u64_field,
};
use crate::{
    Attrs, Harness, HarnessError, Parsed, Pending, RequestIdentity, RequestParent, Settlement,
    SpanOp,
};
use gently_core::Status;

/// The Codex CLI harness adapter.
pub struct Codex;

impl Harness for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn parse(&self, raw: &serde_json::Value) -> Result<Parsed, HarnessError> {
        let event_owned = str_field(raw, "hook_event_name")
            .filter(|s| !s.is_empty())
            .ok_or(HarnessError::MissingField("hook_event_name"))?;
        let event = event_owned.as_str();
        let session_id = str_field(raw, "session_id")
            .filter(|s| !s.is_empty())
            .ok_or(HarnessError::MissingField("session_id"))?;
        let cwd = str_field(raw, "cwd").unwrap_or_default();
        let transcript_path = str_field(raw, "transcript_path");
        let turn_id = str_field(raw, "turn_id").filter(|id| !id.is_empty());
        // These schemas carry the execution context of a normal hook running
        // inside a subagent. Lifecycle hooks carry a child subject instead;
        // Interrupt is main-agent-only in Codex 0.160.0.
        let current_agent_id = if matches!(
            event,
            "UserPromptSubmit"
                | "PreToolUse"
                | "PermissionRequest"
                | "PostToolUse"
                | "Stop"
                | "PreCompact"
                | "PostCompact"
                | "PreModelRequest"
                | "PostModelRequest"
        ) {
            str_field(raw, "agent_id").filter(|id| !id.is_empty())
        } else {
            None
        };

        let ops = match event {
            "SessionStart" => vec![SpanOp::OpenSession {
                attrs: codex_attrs(raw, event),
            }],
            "SessionEnd" => vec![
                settle(Pending::Session, Settlement::NoResult, event),
                SpanOp::CloseSession {
                    status: Status::Ok,
                    attrs: codex_attrs(raw, event),
                },
            ],
            "UserPromptSubmit" => {
                let mut attrs = codex_attrs(raw, event);
                push_first_nonempty_str_length(
                    &mut attrs,
                    "gently.prompt",
                    raw,
                    &["prompt", "user_prompt", "user"],
                );
                vec![SpanOp::OpenTurn { attrs }]
            }
            // Codex runs PostToolUse only for a handler that succeeded: a
            // failed, blocked, rejected or aborted call never reports. A
            // command still running in a background terminal reports later,
            // and that result supersedes this inferred one.
            "Stop" => vec![
                settle(Pending::Turn, Settlement::NoResult, event),
                SpanOp::CloseTurn {
                    status: Status::Ok,
                    attrs: codex_attrs(raw, event),
                },
            ],
            "Interrupt" => {
                let mut attrs = codex_attrs(raw, event);
                attrs.push(("gently.interrupted".into(), "true".into()));
                vec![
                    settle(Pending::Turn, Settlement::Interrupted, event),
                    SpanOp::CloseTurn {
                        status: Status::Unset,
                        attrs,
                    },
                ]
            }
            "PermissionRequest" => {
                let mut attrs = codex_attrs(raw, event);
                push_observed_tool_attrs(&mut attrs, raw);
                vec![SpanOp::Mark {
                    name: event.into(),
                    attrs,
                }]
            }
            "PreToolUse" => {
                let tool_name = str_field(raw, "tool_name")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".into());
                let attrs = tool_attrs(raw, event, &tool_name);
                vec![SpanOp::OpenTool {
                    tool_use_id: str_field(raw, "tool_use_id").filter(|id| !id.is_empty()),
                    tool_name,
                    attrs,
                }]
            }
            "PostToolUse" => {
                let tool_name = str_field(raw, "tool_name")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".into());
                let mut attrs = tool_attrs(raw, event, &tool_name);
                let status = tool_status(&tool_name, raw.get("tool_response"));
                if let Some(resp) = raw.get("tool_response") {
                    push_value_length(&mut attrs, "gently.tool_response", resp);
                }
                vec![SpanOp::CloseTool {
                    tool_use_id: str_field(raw, "tool_use_id").filter(|id| !id.is_empty()),
                    tool_name,
                    status,
                    duration_ms: None,
                    attrs,
                }]
            }
            "SubagentStart" => {
                let Some(agent_id) = str_field(raw, "agent_id").filter(|id| !id.is_empty()) else {
                    let ops = vec![codex_mark(raw, event)];
                    return Ok(Parsed {
                        event_name: event_owned,
                        session_id,
                        cwd,
                        transcript_path,
                        turn_id,
                        agent_id: current_agent_id,
                        ops,
                    });
                };
                vec![SpanOp::OpenAgent {
                    agent_id,
                    parent_tool_use_id: str_field(raw, "tool_use_id").filter(|id| !id.is_empty()),
                    attrs: codex_attrs(raw, event),
                }]
            }
            "SubagentStop" => {
                let Some(agent_id) = str_field(raw, "agent_id").filter(|id| !id.is_empty()) else {
                    let ops = vec![codex_mark(raw, event)];
                    return Ok(Parsed {
                        event_name: event_owned,
                        session_id,
                        cwd,
                        transcript_path,
                        turn_id,
                        agent_id: current_agent_id,
                        ops,
                    });
                };
                vec![
                    settle(
                        Pending::Agent(agent_id.clone()),
                        Settlement::NoResult,
                        event,
                    ),
                    SpanOp::CloseAgent {
                        agent_id,
                        status: Status::Ok,
                        attrs: codex_attrs(raw, event),
                    },
                ]
            }
            // 0.172.0: one per model response attempt, with its token usage.
            "PostModelRequest" => {
                vec![model_request(raw, event).unwrap_or_else(|| codex_mark(raw, event))]
            }
            _ => vec![codex_mark(raw, event)],
        };

        Ok(Parsed {
            event_name: event_owned,
            session_id,
            cwd,
            transcript_path,
            turn_id,
            agent_id: current_agent_id,
            ops,
        })
    }
}

/// Codex-only metadata with bounded values; arbitrary content stays out of attrs.
fn codex_attrs(raw: &serde_json::Value, event: &str) -> Attrs {
    let mut attrs = common_attrs(raw, event);
    // Same key as Claude's adapter, so queries can filter by subagent. On
    // SubagentStart/Stop this is the child itself; elsewhere the executing agent.
    if let Some(id) = str_field(raw, "agent_id").filter(|id| !id.is_empty()) {
        attrs.push(("gently.agent_id".into(), id));
    }
    if matches!(event, "Stop" | "SubagentStop") {
        if let Some(active) = raw
            .get("stop_hook_active")
            .and_then(serde_json::Value::as_bool)
        {
            attrs.push(("gently.stop_hook_active".into(), active.to_string()));
        }
    }
    if matches!(event, "PreCompact" | "PostCompact") {
        if let Some(trigger @ ("manual" | "auto")) =
            raw.get("trigger").and_then(serde_json::Value::as_str)
        {
            attrs.push(("gently.trigger".into(), trigger.into()));
        }
    }
    attrs
}

fn codex_mark(raw: &serde_json::Value, event: &str) -> SpanOp {
    SpanOp::Mark {
        name: event.into(),
        attrs: codex_attrs(raw, event),
    }
}

/// Token counts a `PostModelRequest` reports (`codex_protocol::TokenUsage`).
const TOKEN_USAGE_FIELDS: [&str; 6] = [
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "output_tokens",
    "reasoning_output_tokens",
    "total_tokens",
];

/// A `PostModelRequest` as a model-request span. A response is keyed by its
/// provider `response_id`, unique within the root session: the rollout's
/// `token_usage_record` carries the same id, so a response read back from the
/// rollout later (`gently usage backfill`) is the same span. An attempt that
/// produced no response is keyed by its generation and attempt. Without a
/// request id there is no stable identity: degrade to a marker. Only counts,
/// enumerations and identifiers are kept.
fn model_request(raw: &serde_json::Value, event: &str) -> Option<SpanOp> {
    let request = str_field(raw, "request_id").filter(|id| !id.is_empty())?;
    let attempt = u64_field(raw, "attempt_number").unwrap_or(1);
    let response = str_field(raw, "response_id").filter(|id| !id.is_empty());
    let mut attrs = codex_attrs(raw, event);
    attrs.push(("gently.request_id".into(), request.clone()));
    attrs.push(("gently.attempt".into(), attempt.to_string()));
    if let Some(thread) = str_field(raw, "thread_id").filter(|value| !value.is_empty()) {
        attrs.push(("gently.thread_id".into(), thread));
    }
    if let Some(response) = &response {
        attrs.push(("gently.response_id".into(), response.clone()));
    }
    let kind = str_field(raw, "kind");
    if let Some(kind @ ("sampling" | "foreground_compaction" | "background_compaction")) =
        kind.as_deref()
    {
        attrs.push(("gently.request_kind".into(), kind.into()));
    }
    let status = match str_field(raw, "status").as_deref() {
        Some("completed") => Status::Ok,
        Some("failed") => Status::Error(None),
        _ => Status::Unset,
    };
    if let Some(label @ ("completed" | "failed" | "cancelled")) =
        raw.get("status").and_then(serde_json::Value::as_str)
    {
        attrs.push(("gently.request_status".into(), label.into()));
    }
    // Provider error text can quote request content.
    push_first_str_length(&mut attrs, "gently.error", raw, &["error"]);
    if let Some(usage) = raw.get("token_usage").filter(|usage| usage.is_object()) {
        for field in TOKEN_USAGE_FIELDS {
            if let Some(count) = u64_field(usage, field).filter(|&c| c <= 1_000_000_000_000) {
                attrs.push((format!("gently.usage.{field}"), count.to_string()));
            }
        }
        attrs.push(("gently.usage.source".into(), "hook".into()));
    }
    let (key, identity) = match response {
        Some(response) => (response, RequestIdentity::Response),
        None => (format!("{request}:{attempt}"), RequestIdentity::Scope),
    };
    Some(SpanOp::ModelRequest {
        key,
        identity,
        at_unix_nano: None,
        parent: RequestParent::Turn,
        status,
        attrs,
    })
}

fn tool_attrs(raw: &serde_json::Value, event: &str, tool_name: &str) -> Attrs {
    let mut attrs = codex_attrs(raw, event);
    attrs.push(("gently.tool_name".into(), tool_name.into()));
    if let Some(input) = raw.get("tool_input") {
        push_value_length(&mut attrs, "gently.tool_input", input);
    }
    attrs
}

fn tool_status(tool_name: &str, response: Option<&serde_json::Value>) -> Status {
    // Codex forwards MCP CallToolResult, whose required content array and
    // optional boolean isError are distinct from arbitrary function output.
    // Do not parse shell output, infer status from prose, or trust similarly
    // named keys in a non-MCP tool result.
    if !tool_name.starts_with("mcp__") {
        return Status::Unset;
    }
    let Some(result) = response.and_then(serde_json::Value::as_object) else {
        return Status::Unset;
    };
    if !result
        .get("content")
        .is_some_and(serde_json::Value::is_array)
    {
        return Status::Unset;
    }
    match result.get("isError") {
        Some(serde_json::Value::Bool(true)) => Status::Error(None),
        Some(serde_json::Value::Bool(false)) | None => Status::Ok,
        _ => Status::Unset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    /// Lifecycle ops without the tool settlement that accompanies a close.
    fn lifecycle(ops: &[SpanOp]) -> Vec<SpanOp> {
        ops.iter()
            .filter(|op| !matches!(op, SpanOp::SettleTools { .. }))
            .cloned()
            .collect()
    }

    #[test]
    fn pre_then_post_tool_use_pairs_via_tool_use_id() {
        let h = Codex;
        let pre = json!({"hook_event_name":"PreToolUse","session_id":"s",
            "cwd":"/w","tool_name":"shell_command","tool_use_id":"call_1",
            "tool_input":{"command":"ls"}});
        let parsed = h.parse(&pre).unwrap();
        assert_eq!(parsed.session_id, "s");
        match &parsed.ops[..] {
            [SpanOp::OpenTool {
                tool_use_id,
                tool_name,
                ..
            }] => {
                assert_eq!(tool_use_id.as_deref(), Some("call_1"));
                assert_eq!(tool_name, "shell_command");
            }
            other => panic!("expected OpenTool, got {other:?}"),
        }
        // raw tool_input content is measured, never placed verbatim in a span
        let pre_attrs = format!("{:?}", parsed.ops);
        assert!(pre_attrs.contains("gently.tool_input.bytes"));
        assert!(!pre_attrs.contains("\"ls\""));

        let post = json!({"hook_event_name":"PostToolUse","session_id":"s",
            "cwd":"/w","tool_name":"shell_command","tool_use_id":"call_1",
            "tool_response":{"output":"a"}});
        let parsed = h.parse(&post).unwrap();
        match &parsed.ops[..] {
            [SpanOp::CloseTool {
                tool_use_id,
                status,
                ..
            }] => {
                assert_eq!(tool_use_id.as_deref(), Some("call_1"));
                assert_eq!(*status, Status::Unset);
            }
            other => panic!("expected CloseTool, got {other:?}"),
        }
    }

    #[test]
    fn user_prompt_opens_turn_with_length_not_content() {
        let parsed = Codex
            .parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"s",
                "prompt":"secret content here"}),
            )
            .unwrap();
        match &parsed.ops[..] {
            [SpanOp::OpenTurn { attrs }] => {
                let joined = format!("{attrs:?}");
                assert!(joined.contains("gently.prompt.bytes"));
                assert!(joined.contains("gently.prompt.bytes"));
                assert!(!joined.contains("secret content"));
            }
            other => panic!("expected OpenTurn, got {other:?}"),
        }
    }

    #[test]
    fn assistant_message_gets_length_not_content() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"Stop","session_id":"s",
                "last_assistant_message":"assistant secret here"}))
            .unwrap();
        match &lifecycle(&parsed.ops)[..] {
            [SpanOp::CloseTurn { attrs, .. }] => {
                let joined = format!("{attrs:?}");
                assert!(joined.contains("gently.assistant.bytes"));
                assert!(joined.contains("gently.assistant.bytes"));
                assert!(!joined.contains("assistant secret"));
            }
            other => panic!("expected CloseTurn, got {other:?}"),
        }
    }

    #[test]
    fn session_start_then_stop_open_and_close_turn() {
        let h = Codex;
        let start = h
            .parse(&json!({"hook_event_name":"SessionStart","session_id":"s","cwd":"/w"}))
            .unwrap();
        assert!(matches!(&start.ops[..], [SpanOp::OpenSession { .. }]));

        let stop = h
            .parse(&json!({"hook_event_name":"Stop","session_id":"s"}))
            .unwrap();
        assert!(matches!(
            &lifecycle(&stop.ops)[..],
            [SpanOp::CloseTurn {
                status: Status::Ok,
                ..
            }]
        ));
    }

    #[test]
    fn subagent_start_opens_agent_when_id_present() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStart","session_id":"s",
                "agent_id":"ag1","tool_use_id":"call_2","agent_type":"explore"}))
            .unwrap();
        match &parsed.ops[..] {
            [SpanOp::OpenAgent {
                agent_id,
                parent_tool_use_id,
                ..
            }] => {
                assert_eq!(agent_id, "ag1");
                assert_eq!(parent_tool_use_id.as_deref(), Some("call_2"));
            }
            other => panic!("expected OpenAgent, got {other:?}"),
        }
    }

    #[test]
    fn subagent_without_id_falls_back_to_mark() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStart","session_id":"s"}))
            .unwrap();
        assert!(matches!(&parsed.ops[..], [SpanOp::Mark { name, .. }] if name == "SubagentStart"));
    }

    #[test]
    fn permission_request_becomes_mark() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"PermissionRequest","session_id":"s"}))
            .unwrap();
        assert!(
            matches!(&parsed.ops[..], [SpanOp::Mark { name, .. }] if name == "PermissionRequest")
        );
    }

    #[test]
    fn subagent_stop_closes_agent_when_id_present() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStop","session_id":"s","agent_id":"ag1"}))
            .unwrap();
        match &lifecycle(&parsed.ops)[..] {
            [SpanOp::CloseAgent {
                agent_id, status, ..
            }] => {
                assert_eq!(agent_id, "ag1");
                assert_eq!(*status, Status::Ok);
            }
            other => panic!("expected CloseAgent, got {other:?}"),
        }
    }

    #[test]
    fn subagent_stop_without_id_falls_back_to_mark() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStop","session_id":"s"}))
            .unwrap();
        assert!(matches!(&parsed.ops[..], [SpanOp::Mark { name, .. }] if name == "SubagentStop"));
    }

    #[test]
    fn missing_event_name_errors() {
        assert!(Codex.parse(&json!({"session_id":"s"})).is_err());
    }

    #[test]
    fn captures_model_and_source_from_payload() {
        // SessionStart carries both `model` and `source`.
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SessionStart","session_id":"s",
                "model":"gpt-test","source":"resume"}))
            .unwrap();
        let attrs = format!("{:?}", parsed.ops);
        assert!(attrs.contains("gently.model"));
        assert!(attrs.contains("gpt-test"));
        assert!(attrs.contains("gently.source"));
        assert!(attrs.contains("resume"));

        // A turn-scoped event carries `model` but no `source`.
        let parsed = Codex
            .parse(
                &json!({"hook_event_name":"UserPromptSubmit","session_id":"s",
                "turn_id":"t1","model":"gpt-test-codex"}),
            )
            .unwrap();
        let attrs = format!("{:?}", parsed.ops);
        assert!(attrs.contains("gently.model"));
        assert!(attrs.contains("gpt-test-codex"));
        assert!(!attrs.contains("gently.source"));
    }

    #[test]
    fn captures_agent_transcript_path_on_subagent_stop() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStop","session_id":"s",
                "agent_id":"ag1","agent_transcript_path":"/tmp/ag1.jsonl"}))
            .unwrap();
        let attrs = format!("{:?}", parsed.ops);
        assert!(attrs.contains("gently.agent_transcript_path"));
        assert!(attrs.contains("/tmp/ag1.jsonl"));
    }

    // Synthetic payloads matching the 0.160.0 command-input schemas; never
    // captured from a user's prompt, rollout, environment, or authentication.
    #[test]
    fn session_end_closes_session_with_nullable_transcript() {
        let parsed = Codex
            .parse(&json!({
                "hook_event_name": "SessionEnd", "session_id": "s", "cwd": "/w",
                "transcript_path": null, "reason": "other"
            }))
            .unwrap();
        assert_eq!(parsed.transcript_path, None);
        assert!(matches!(
            &lifecycle(&parsed.ops)[..],
            [SpanOp::CloseSession {
                status: Status::Ok,
                ..
            }]
        ));
    }

    #[test]
    fn interrupt_closes_exact_turn_without_recording_a_failure() {
        let parsed = Codex
            .parse(&json!({
                "hook_event_name": "Interrupt", "session_id": "s", "cwd": "/w",
                "turn_id": "interrupted-turn", "permission_mode": "default"
            }))
            .unwrap();
        assert_eq!(parsed.turn_id.as_deref(), Some("interrupted-turn"));
        match &lifecycle(&parsed.ops)[..] {
            [SpanOp::CloseTurn { status, attrs }] => {
                assert_eq!(*status, Status::Unset);
                assert!(attrs.contains(&("gently.interrupted".into(), "true".into())));
            }
            other => panic!("expected interrupted CloseTurn, got {other:?}"),
        }
    }

    #[test]
    fn compaction_marks_keep_trigger_and_active_turn() {
        for event in ["PreCompact", "PostCompact"] {
            for trigger in ["manual", "auto"] {
                let parsed = Codex
                    .parse(&json!({
                        "hook_event_name": event, "session_id": "s", "turn_id": "t",
                        "transcript_path": null, "model": "gpt-test", "trigger": trigger
                    }))
                    .unwrap();
                assert_eq!(parsed.turn_id.as_deref(), Some("t"));
                match &parsed.ops[..] {
                    [SpanOp::Mark { name, attrs }] => {
                        assert_eq!(name, event);
                        assert!(attrs.contains(&("gently.trigger".into(), trigger.into())));
                    }
                    other => panic!("expected compaction Mark, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn compaction_does_not_record_unrecognized_trigger_content() {
        let parsed = Codex
            .parse(&json!({
                "hook_event_name": "PreCompact", "session_id": "s",
                "trigger": "private arbitrary text"
            }))
            .unwrap();
        assert!(!format!("{:?}", parsed.ops).contains("private arbitrary text"));
    }

    #[test]
    fn stop_retains_hook_reentry_flag() {
        for event in ["Stop", "SubagentStop"] {
            let parsed = Codex
                .parse(&json!({
                    "hook_event_name": event, "session_id": "s", "agent_id": "agent",
                    "stop_hook_active": true, "last_assistant_message": null
                }))
                .unwrap();
            let ops = lifecycle(&parsed.ops);
            let attrs = match &ops[..] {
                [SpanOp::CloseTurn { attrs, .. }] | [SpanOp::CloseAgent { attrs, .. }] => attrs,
                other => panic!("expected lifecycle close, got {other:?}"),
            };
            assert!(attrs.contains(&("gently.stop_hook_active".into(), "true".into())));
            assert!(!attrs
                .iter()
                .any(|(key, _)| key.starts_with("gently.assistant.")));
        }
    }

    #[test]
    fn mcp_structured_result_classifies_failure_without_leaking_content() {
        for (response, expected) in [
            (
                json!({"content": [{"type": "text", "text": "private tool output"}], "isError": true}),
                Status::Error(None),
            ),
            (json!({"content": [], "isError": false}), Status::Ok),
            (json!({"content": []}), Status::Ok),
            (json!({"content": [], "isError": "false"}), Status::Unset),
        ] {
            let parsed = Codex
                .parse(&json!({
                    "hook_event_name": "PostToolUse", "session_id": "s", "turn_id": "t",
                    "tool_name": "mcp__example__read", "tool_use_id": "call-mcp",
                    "tool_input": {"query": "private tool input"}, "tool_response": response
                }))
                .unwrap();
            match &parsed.ops[..] {
                [SpanOp::CloseTool {
                    status,
                    tool_use_id,
                    attrs,
                    ..
                }] => {
                    assert_eq!(*status, expected);
                    assert_eq!(tool_use_id.as_deref(), Some("call-mcp"));
                    let attrs = format!("{attrs:?}");
                    assert!(attrs.contains("gently.tool_response.bytes"));
                    assert!(attrs.contains("gently.tool_input.bytes"));
                    assert!(!attrs.contains("private tool output"));
                    assert!(!attrs.contains("private tool input"));
                }
                other => panic!("expected CloseTool, got {other:?}"),
            }
        }
    }

    #[test]
    fn opaque_tool_result_does_not_infer_success_or_failure() {
        // Unified exec emits only output text, including for a nonzero exit.
        // A line that resembles an exit header can also be user-produced text.
        for (tool_name, response) in [
            (
                "Bash",
                json!("Process exited with code 9\nprivate tool output"),
            ),
            ("Bash", json!({"exit_code": 9, "success": false})),
            (
                "apply_patch",
                json!("Success. Updated the following files:\nM file"),
            ),
            (
                "mcp__example__read",
                json!("private output without a CallToolResult"),
            ),
            ("custom", json!({"content": [], "isError": true})),
        ] {
            let parsed = Codex
                .parse(&json!({
                    "hook_event_name": "PostToolUse", "session_id": "s",
                    "tool_name": tool_name, "tool_use_id": "call-opaque", "tool_response": response
                }))
                .unwrap();
            assert!(matches!(
                &parsed.ops[..],
                [SpanOp::CloseTool {
                    status: Status::Unset,
                    ..
                }]
            ));
            assert!(!format!("{:?}", parsed.ops).contains("private tool output"));
        }
    }

    #[test]
    fn permission_request_records_only_tool_metadata_and_input_length() {
        let parsed = Codex
            .parse(&json!({
                "hook_event_name": "PermissionRequest", "session_id": "s", "turn_id": "t",
                "tool_name": "Bash", "tool_input": {"command": "private command"}
            }))
            .unwrap();
        match &parsed.ops[..] {
            [SpanOp::Mark { name, attrs }] => {
                assert_eq!(name, "PermissionRequest");
                assert!(attrs.contains(&("gently.hook.tool_name".into(), "Bash".into())));
                let attrs = format!("{attrs:?}");
                assert!(attrs.contains("gently.tool_input.bytes"));
                assert!(!attrs.contains("private command"));
            }
            other => panic!("expected permission Mark, got {other:?}"),
        }
    }

    #[test]
    fn subagent_execution_hooks_preserve_root_session_and_current_agent() {
        for event in [
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "Stop",
            "PreCompact",
            "PostCompact",
        ] {
            let parsed = Codex
                .parse(&json!({
                    "hook_event_name": event, "session_id": "root-session", "turn_id": "child-turn",
                    "agent_id": "child-agent", "agent_type": "explorer", "transcript_path": null,
                    "tool_name": "Bash", "tool_use_id": "child-call", "trigger": "auto"
                }))
                .unwrap();
            assert_eq!(parsed.session_id, "root-session");
            assert_eq!(parsed.agent_id.as_deref(), Some("child-agent"), "{event}");
            assert_eq!(parsed.turn_id.as_deref(), Some("child-turn"));
        }
    }

    // Shape of real subagent tool hooks. Codex 0.160.0 and 0.163.0 share the
    // agent fields (schema.rs is identical there); the id is the child thread id.
    fn subagent_tool_payload(event: &str, with_model: bool) -> serde_json::Value {
        let mut v = json!({
            "hook_event_name": event, "session_id": "019e0000-0000-7000-8000-00000000root",
            "turn_id": "019e0000-0000-7000-8000-0000000turn1", "transcript_path": null,
            "cwd": "/w", "permission_mode": "default", "tool_name": "Bash",
            "tool_input": {"command": "ls"}, "tool_use_id": "call_child_1",
            "agent_id": "019e0000-0000-7000-8000-0000000child", "agent_type": "worker",
        });
        if with_model {
            v["model"] = json!("gpt-test");
        }
        if event == "PostToolUse" {
            v["tool_response"] = json!("ok");
        }
        v
    }

    #[test]
    fn subagent_tool_hooks_record_agent_id_for_both_codex_versions() {
        for with_model in [false, true] {
            for event in ["PreToolUse", "PostToolUse"] {
                let parsed = Codex
                    .parse(&subagent_tool_payload(event, with_model))
                    .unwrap();
                assert_eq!(
                    parsed.agent_id.as_deref(),
                    Some("019e0000-0000-7000-8000-0000000child")
                );
                let (SpanOp::OpenTool { attrs, .. } | SpanOp::CloseTool { attrs, .. }) =
                    &parsed.ops[0]
                else {
                    panic!("expected tool op");
                };
                assert!(attrs.contains(&(
                    "gently.agent_id".into(),
                    "019e0000-0000-7000-8000-0000000child".into()
                )));
                assert!(attrs.contains(&("gently.agent_type".into(), "worker".into())));
            }
        }
    }

    #[test]
    fn agent_type_without_agent_id_is_recorded_but_never_invents_a_parent() {
        // Not seen in Codex source (both fields are set together), but if a
        // future release splits them we keep root parenting rather than guess.
        let mut payload = subagent_tool_payload("PreToolUse", true);
        payload.as_object_mut().unwrap().remove("agent_id");
        let parsed = Codex.parse(&payload).unwrap();
        assert_eq!(parsed.agent_id, None);
        let SpanOp::OpenTool { attrs, .. } = &parsed.ops[0] else {
            panic!("expected OpenTool");
        };
        assert!(attrs.contains(&("gently.agent_type".into(), "worker".into())));
        assert!(!attrs.iter().any(|(k, _)| k == "gently.agent_id"));
    }

    #[test]
    fn lifecycle_events_record_the_child_as_agent_id_attr() {
        let parsed = Codex
            .parse(&json!({"hook_event_name":"SubagentStart","session_id":"s",
                "agent_id":"ag1","agent_type":"worker"}))
            .unwrap();
        let [SpanOp::OpenAgent { attrs, .. }] = &parsed.ops[..] else {
            panic!("expected OpenAgent");
        };
        assert!(attrs.contains(&("gently.agent_id".into(), "ag1".into())));
    }

    #[test]
    fn lifecycle_agent_id_is_child_subject_not_execution_context() {
        for event in [
            "SubagentStart",
            "SubagentStop",
            "SessionStart",
            "SessionEnd",
            "Interrupt",
        ] {
            let parsed = Codex.parse(&json!({
                "hook_event_name": event, "session_id": "root-session", "agent_id": "child-agent"
            })).unwrap();
            assert_eq!(parsed.agent_id, None, "{event}");
        }
        let root = Codex
            .parse(&json!({
                "hook_event_name": "Stop", "session_id": "root-session", "agent_id": null
            }))
            .unwrap();
        assert_eq!(root.agent_id, None);
    }

    #[test]
    fn empty_turn_and_current_agent_ids_keep_legacy_root_context() {
        let parsed = Codex
            .parse(&json!({
                "hook_event_name": "PreToolUse", "session_id": "root-session",
                "turn_id": "", "agent_id": "", "tool_name": "Bash", "tool_use_id": "call"
            }))
            .unwrap();
        assert_eq!(parsed.turn_id, None);
        assert_eq!(parsed.agent_id, None);
        assert!(matches!(&parsed.ops[..], [SpanOp::OpenTool { .. }]));
    }

    /// Shape of a Codex 0.172.0 `PostModelRequest` input (schema
    /// `model-request.command.input`); values are invented.
    fn post_model_request() -> serde_json::Value {
        json!({
            "kind": "sampling", "request_id": "req-1", "attempt_number": 2,
            "session_id": "root", "thread_id": "thread-child", "turn_id": "turn-1",
            "cwd": "/w", "transcript_path": null, "model": "gpt-test",
            "agent_id": "thread-child", "agent_type": "worker",
            "hook_event_name": "PostModelRequest", "status": "completed",
            "error": null, "response_id": "resp-1",
            "token_usage": {"input_tokens": 1200, "cached_input_tokens": 1000,
                "cache_write_input_tokens": 0, "output_tokens": 80,
                "reasoning_output_tokens": 30, "total_tokens": 1280}
        })
    }

    #[test]
    fn post_model_request_records_usage_per_response_attempt() {
        let parsed = Codex.parse(&post_model_request()).unwrap();
        assert_eq!(parsed.agent_id.as_deref(), Some("thread-child"));
        assert_eq!(parsed.turn_id.as_deref(), Some("turn-1"));
        let [SpanOp::ModelRequest {
            key,
            identity,
            parent,
            status,
            attrs,
            ..
        }] = &parsed.ops[..]
        else {
            panic!("expected one model request, got {:?}", parsed.ops)
        };
        // Keyed by the response, as the rollout's token_usage_record is.
        assert_eq!(
            (key.as_str(), *identity),
            ("resp-1", RequestIdentity::Response)
        );
        assert_eq!(*parent, RequestParent::Turn);
        assert_eq!(*status, Status::Ok);
        for (k, v) in [
            ("gently.model", "gpt-test"),
            ("gently.request_kind", "sampling"),
            ("gently.request_status", "completed"),
            ("gently.response_id", "resp-1"),
            ("gently.thread_id", "thread-child"),
            ("gently.usage.input_tokens", "1200"),
            ("gently.usage.cached_input_tokens", "1000"),
            ("gently.usage.cache_write_input_tokens", "0"),
            ("gently.usage.output_tokens", "80"),
            ("gently.usage.reasoning_output_tokens", "30"),
            ("gently.usage.total_tokens", "1280"),
            ("gently.usage.source", "hook"),
        ] {
            assert!(attrs.contains(&(k.into(), v.into())), "{k}: {attrs:?}");
        }
    }

    #[test]
    fn failed_and_cancelled_requests_keep_status_without_error_text() {
        let mut failed = post_model_request();
        failed["status"] = json!("failed");
        failed["error"] = json!("synthetic provider error quoting private input");
        failed["token_usage"] = serde_json::Value::Null;
        failed["response_id"] = serde_json::Value::Null;
        let parsed = Codex.parse(&failed).unwrap();
        let [SpanOp::ModelRequest {
            key,
            identity,
            status,
            attrs,
            ..
        }] = &parsed.ops[..]
        else {
            panic!("expected a model request")
        };
        // No response: keyed by generation and attempt within its scope.
        assert_eq!(
            (key.as_str(), *identity),
            ("req-1:2", RequestIdentity::Scope)
        );
        assert_eq!(*status, Status::Error(None));
        assert!(attrs.contains(&("gently.error.bytes".into(), "46".into())));
        assert!(!attrs.iter().any(|(k, _)| k.starts_with("gently.usage.")));
        assert!(!format!("{parsed:?}").contains("private input"));

        let mut cancelled = post_model_request();
        cancelled["status"] = json!("cancelled");
        let parsed = Codex.parse(&cancelled).unwrap();
        assert!(matches!(
            &parsed.ops[..],
            [SpanOp::ModelRequest {
                status: Status::Unset,
                ..
            }]
        ));

        let mut anonymous = post_model_request();
        anonymous.as_object_mut().unwrap().remove("request_id");
        let parsed = Codex.parse(&anonymous).unwrap();
        assert!(
            matches!(&parsed.ops[..], [SpanOp::Mark { name, .. }] if name == "PostModelRequest")
        );
    }

    #[test]
    fn empty_lifecycle_agent_id_falls_back_to_marker() {
        for event in ["SubagentStart", "SubagentStop"] {
            let parsed = Codex
                .parse(&json!({
                    "hook_event_name": event, "session_id": "root-session", "agent_id": ""
                }))
                .unwrap();
            assert_eq!(parsed.agent_id, None);
            assert!(matches!(&parsed.ops[..], [SpanOp::Mark { name, .. }] if name == event));
        }
    }

    #[test]
    fn rejects_empty_event_or_session_and_defaults_empty_tool_name() {
        assert!(Codex
            .parse(&json!({"hook_event_name":"","session_id":"s"}))
            .is_err());
        assert!(Codex
            .parse(&json!({"hook_event_name":"Stop","session_id":""}))
            .is_err());
        let pre = Codex
            .parse(&json!({"hook_event_name":"PreToolUse","session_id":"s"}))
            .unwrap();
        assert!(
            matches!(&pre.ops[..], [SpanOp::OpenTool { tool_name, .. }] if tool_name == "unknown")
        );

        let mut huge_usage = post_model_request();
        huge_usage["token_usage"]["input_tokens"] = json!(1_000_000_000_001u64);
        let parsed = Codex.parse(&huge_usage).unwrap();
        match &parsed.ops[..] {
            [SpanOp::ModelRequest { attrs, .. }] => {
                assert!(!attrs.iter().any(|(k, _)| k == "gently.usage.input_tokens"));
            }
            other => panic!("expected ModelRequest, got {other:?}"),
        }
    }
}
