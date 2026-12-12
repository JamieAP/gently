//! Google Antigravity hook adapter, checked against Antigravity CLI 1.5.27.
//!
//! Antigravity emits camelCase protojson payloads across six documented hook
//! events (`SessionStart`, `PreInvocation`, `PostInvocation`, `PreToolUse`,
//! `PostToolUse`, `Stop`) configured in `~/.gemini/config/hooks.json` (shared
//! by Antigravity CLI, Antigravity 2.0, and Antigravity IDE).
//!
//! `PreInvocation` fires before every model call in a turn (`invocationNum` 0
//! at turn start, then 1, 2, ...). Invocation 0 (or omitted proto3 default 0)
//! opens a turn; follow-up invocations and `PostInvocation` become turn markers.
//! When `rootConversationId` differs from `conversationId`, the root session
//! owns the trace and `conversationId` scopes the executing subagent.
//!
//! Content-bearing fields (`lastUserInput`, `toolCall.args`, `result`, `error`)
//! are never copied into metadata; only byte lengths are recorded.

use crate::hooks::{
    push_first_nonempty_str_length, push_length, push_value_length, str_field, u64_field,
};
use crate::{Attrs, Harness, HarnessError, Parsed, Pending, Settlement, SpanOp};
use gently_core::Status;
use serde_json::Value;

/// The Google Antigravity harness adapter.
pub struct Antigravity;

impl Harness for Antigravity {
    fn name(&self) -> &'static str {
        "antigravity"
    }

    fn parse(&self, raw: &Value) -> Result<Parsed, HarnessError> {
        let event_owned = str_field(raw, "hookEventName")
            .filter(|s| !s.is_empty())
            .ok_or(HarnessError::MissingField("hookEventName"))?;
        let event = event_owned.as_str();
        let conversation_id = str_field(raw, "conversationId")
            .filter(|s| !s.is_empty())
            .ok_or(HarnessError::MissingField("conversationId"))?;

        // When a subagent runs as a child conversation, `rootConversationId`
        // keeps its spans inside the parent trace while `conversationId` scopes
        // the executing agent.
        let root_conversation_id = str_field(raw, "rootConversationId").filter(|s| !s.is_empty());
        let (session_id, agent_id) = match root_conversation_id {
            Some(root) if root != conversation_id => (root, Some(conversation_id)),
            _ => (conversation_id, None),
        };

        let cwd = str_field(raw, "cwd")
            .filter(|s| !s.is_empty())
            .or_else(|| {
                raw.get("workspacePaths")
                    .and_then(Value::as_array)
                    .and_then(|paths| paths.first())
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();

        let raw_transcript_path = str_field(raw, "transcriptPath").filter(|s| !s.is_empty());
        // Keep Resource.transcript_path strictly for the root session so child
        // subagents do not split span_resources; mirror Claude/Codex by placing
        // a subagent's own transcript path in `gently.agent_transcript_path`.
        let (transcript_path, agent_transcript_path) = if agent_id.is_some() {
            (None, raw_transcript_path)
        } else {
            (raw_transcript_path, None)
        };
        let agent_tp = agent_transcript_path.as_deref();
        // Forward-compatible if Antigravity adds a turn/prompt identifier.
        let turn_id = str_field(raw, "turnId")
            .or_else(|| str_field(raw, "promptId"))
            .filter(|id| !id.is_empty());

        let ops = match event {
            "SessionStart" => vec![SpanOp::OpenSession {
                attrs: antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp),
            }],
            "PreInvocation" => {
                let mut attrs = antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp);
                let is_turn_start = match raw.get("invocationNum") {
                    None | Some(Value::Null) => {
                        attrs.push(("gently.invocation_num".into(), "0".into()));
                        true
                    }
                    Some(v) => match v.as_u64() {
                        Some(0) => {
                            attrs.push(("gently.invocation_num".into(), "0".into()));
                            true
                        }
                        Some(n) => {
                            attrs.push(("gently.invocation_num".into(), n.to_string()));
                            false
                        }
                        None => false,
                    },
                };
                if let Some(steps) = u64_field(raw, "initialNumSteps") {
                    attrs.push(("gently.initial_num_steps".into(), steps.to_string()));
                }
                if is_turn_start {
                    // `lastUserInput` repeats on every event; measure it once
                    // at turn open so prompt length lives on the turn span.
                    push_first_nonempty_str_length(
                        &mut attrs,
                        "gently.prompt",
                        raw,
                        &["lastUserInput"],
                    );
                    vec![SpanOp::OpenTurn { attrs }]
                } else {
                    vec![SpanOp::Mark {
                        name: event.into(),
                        attrs,
                    }]
                }
            }
            "PostInvocation" => {
                let mut attrs = antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp);
                if let Some(n) = u64_field(raw, "invocationNum") {
                    attrs.push(("gently.invocation_num".into(), n.to_string()));
                }
                if let Some(steps) = u64_field(raw, "initialNumSteps") {
                    attrs.push(("gently.initial_num_steps".into(), steps.to_string()));
                }
                vec![SpanOp::Mark {
                    name: event.into(),
                    attrs,
                }]
            }
            "PreToolUse" => {
                let (tool_use_id, tool_name, args) = tool_call_fields(raw);
                let mut attrs = antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp);
                attrs.push(("gently.tool_name".into(), tool_name.clone()));
                if let Some(step_idx) = u64_field(raw, "stepIdx") {
                    attrs.push(("gently.step_idx".into(), step_idx.to_string()));
                }
                if let Some(args) = args {
                    push_value_length(&mut attrs, "gently.tool_input", args);
                }
                vec![SpanOp::OpenTool {
                    tool_use_id,
                    tool_name,
                    attrs,
                }]
            }
            "PostToolUse" => {
                let (tool_use_id, tool_name, args) = tool_call_fields(raw);
                let mut attrs = antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp);
                attrs.push(("gently.tool_name".into(), tool_name.clone()));
                if let Some(step_idx) = u64_field(raw, "stepIdx") {
                    attrs.push(("gently.step_idx".into(), step_idx.to_string()));
                }
                if let Some(args) = args {
                    push_value_length(&mut attrs, "gently.tool_input", args);
                }
                if let Some(result) = raw.get("result").filter(|v| !v.is_null()) {
                    match result.as_str() {
                        Some(s) if !s.is_empty() => {
                            push_length(&mut attrs, "gently.tool_response", s.as_bytes())
                        }
                        Some(_) => {}
                        None => push_value_length(&mut attrs, "gently.tool_response", result),
                    }
                }
                let has_error = push_non_empty_error_length(&mut attrs, raw);
                let status = if has_error {
                    Status::Error(None)
                } else {
                    Status::Ok
                };
                vec![SpanOp::CloseTool {
                    tool_use_id,
                    tool_name,
                    status,
                    duration_ms: None,
                    attrs,
                }]
            }
            "Stop" => {
                let mut attrs = antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp);
                if let Some(exec_num) = u64_field(raw, "executionNum") {
                    attrs.push(("gently.execution_num".into(), exec_num.to_string()));
                }
                if let Some(idle) = raw.get("fullyIdle").and_then(Value::as_bool) {
                    attrs.push(("gently.fully_idle".into(), idle.to_string()));
                }
                if let Some(cont) = raw.get("continuationActive").and_then(Value::as_bool) {
                    attrs.push(("gently.continuation_active".into(), cont.to_string()));
                }
                push_first_nonempty_str_length(
                    &mut attrs,
                    "gently.assistant",
                    raw,
                    &[
                        "lastAssistantMessage",
                        "assistantMessage",
                        "last_assistant_message",
                        "assistant",
                    ],
                );
                let has_error = push_non_empty_error_length(&mut attrs, raw);
                let status = stop_status(raw, has_error, &mut attrs);
                let outcome = match str_field(raw, "terminationReason").as_deref() {
                    Some("USER_CANCELED") => Settlement::Interrupted,
                    _ => Settlement::NoResult,
                };
                let mut ops = vec![
                    SpanOp::SettleTools {
                        pending: Pending::Turn,
                        outcome,
                        attrs: vec![("gently.settled_by".into(), "Stop".into())],
                    },
                    SpanOp::CloseTurn {
                        status: status.clone(),
                        attrs: attrs.clone(),
                    },
                ];
                if let Some(child_id) = agent_id.as_ref() {
                    ops.push(SpanOp::TouchAgent {
                        agent_id: child_id.clone(),
                        status,
                        attrs: antigravity_attrs(raw, event, Some(child_id), agent_tp),
                    });
                }
                ops
            }
            _ => vec![SpanOp::Mark {
                name: event.into(),
                attrs: antigravity_attrs(raw, event, agent_id.as_deref(), agent_tp),
            }],
        };

        Ok(Parsed {
            event_name: event_owned,
            session_id,
            cwd,
            transcript_path,
            turn_id,
            agent_id,
            ops,
        })
    }
}

fn antigravity_attrs(
    raw: &Value,
    event: &str,
    agent_id: Option<&str>,
    agent_transcript_path: Option<&str>,
) -> Attrs {
    let mut attrs = vec![("gently.event".to_string(), event.to_string())];
    if let Some(model) = str_field(raw, "modelName").filter(|s| !s.is_empty()) {
        attrs.push(("gently.model".into(), model));
    }
    if let Some(id) = agent_id {
        attrs.push(("gently.agent_id".into(), id.into()));
        if let Some(kind) = str_field(raw, "agentType")
            .or_else(|| str_field(raw, "agentName"))
            .filter(|k| {
                (1..=64).contains(&k.len())
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            })
        {
            attrs.push(("gently.agent_type".into(), kind));
        }
        let root_id = str_field(raw, "rootConversationId");
        if let Some(parent_id) = str_field(raw, "parentConversationId").filter(|p| {
            !p.is_empty() && p != id && root_id.as_deref() != Some(p.as_str())
        }) {
            attrs.push(("gently.parent_agent_id".into(), parent_id));
        }
    }
    if let Some(path) = agent_transcript_path {
        attrs.push(("gently.agent_transcript_path".into(), path.into()));
    }
    attrs
}

fn tool_call_fields(raw: &Value) -> (Option<String>, String, Option<&Value>) {
    let tc = raw.get("toolCall").and_then(Value::as_object);
    let id = tc
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let name = tc
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let args = tc.and_then(|o| o.get("args")).filter(|v| !v.is_null());
    (id, name, args)
}

fn push_non_empty_error_length(attrs: &mut Attrs, raw: &Value) -> bool {
    match str_field(raw, "error") {
        Some(err) if !err.is_empty() => {
            push_length(attrs, "gently.error", err.as_bytes());
            true
        }
        _ => false,
    }
}

fn stop_status(raw: &Value, has_error: bool, attrs: &mut Attrs) -> Status {
    let reason = str_field(raw, "terminationReason").filter(|s| !s.is_empty());
    let Some(reason) = reason else {
        return if has_error {
            Status::Error(None)
        } else {
            Status::Ok
        };
    };
    // Only documented `ExecutorTerminationReason` enum values are safe to store
    // verbatim; arbitrary strings are omitted from public metadata.
    let status = match reason.as_str() {
        "NO_TOOL_CALL" | "INJECTED_RESPONSE" | "TERMINAL_STEP_TYPE" => {
            attrs.push(("gently.termination_reason".into(), reason));
            if has_error {
                Status::Error(None)
            } else {
                Status::Ok
            }
        }
        "USER_CANCELED" => {
            attrs.push(("gently.termination_reason".into(), reason));
            attrs.push(("gently.interrupted".into(), "true".into()));
            Status::Unset
        }
        "ERROR" | "MAX_INVOCATIONS" | "MAX_FORCED_INVOCATIONS" | "MAX_TOKEN_BUDGET_EXCEEDED" => {
            attrs.push(("gently.termination_reason".into(), reason));
            Status::Error(None)
        }
        "TERMINAL_CUSTOM_HOOK" => {
            attrs.push(("gently.termination_reason".into(), reason));
            if has_error {
                Status::Error(None)
            } else {
                Status::Unset
            }
        }
        _ => {
            if has_error {
                Status::Error(None)
            } else {
                Status::Unset
            }
        }
    };
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn missing_required_fields_error() {
        assert!(Antigravity.parse(&json!({"conversationId": "c1"})).is_err());
        assert!(Antigravity
            .parse(&json!({"hookEventName": "SessionStart"}))
            .is_err());
        assert!(Antigravity
            .parse(&json!({"hookEventName": "", "conversationId": "c1"}))
            .is_err());
        assert!(Antigravity
            .parse(&json!({"hookEventName": "SessionStart", "conversationId": ""}))
            .is_err());
    }

    #[test]
    fn session_start_extracts_context_and_workspace_fallback() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "SessionStart",
                "conversationId": "conv-1",
                "rootConversationId": "conv-1",
                "workspacePaths": ["/workspace/demo"],
                "transcriptPath": "/tmp/transcript.jsonl",
                "modelName": "gemini-4-carbon-low",
                "lastUserInput": "private prompt must not leak"
            }))
            .unwrap();
        assert_eq!(parsed.event_name, "SessionStart");
        assert_eq!(parsed.session_id, "conv-1");
        assert_eq!(parsed.agent_id, None);
        assert_eq!(parsed.cwd, "/workspace/demo");
        assert_eq!(
            parsed.transcript_path.as_deref(),
            Some("/tmp/transcript.jsonl")
        );
        match &parsed.ops[..] {
            [SpanOp::OpenSession { attrs }] => {
                assert!(attrs.contains(&("gently.event".into(), "SessionStart".into())));
                assert!(attrs.contains(&("gently.model".into(), "gemini-4-carbon-low".into())));
                let rendered = format!("{attrs:?}");
                assert!(!rendered.contains("private prompt"));
                assert!(!rendered.contains("gently.prompt.bytes"));
            }
            other => panic!("expected OpenSession, got {other:?}"),
        }
    }

    #[test]
    fn subagent_root_conversation_id_scopes_child_under_root_trace() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "child-conv",
                "rootConversationId": "root-conv",
                "cwd": "/workspace/demo",
                "transcriptPath": "/tmp/child-transcript.jsonl",
                "toolCall": {"id": "call_1", "name": "read_file", "args": {"Path": "a.rs"}}
            }))
            .unwrap();
        assert_eq!(parsed.session_id, "root-conv");
        assert_eq!(parsed.agent_id.as_deref(), Some("child-conv"));
        assert_eq!(
            parsed.transcript_path, None,
            "subagent transcript must not split root Resource.transcript_path"
        );
        match &parsed.ops[..] {
            [SpanOp::OpenTool { attrs, .. }] => {
                assert!(attrs.contains(&("gently.agent_id".into(), "child-conv".into())));
                assert!(attrs.contains(&(
                    "gently.agent_transcript_path".into(),
                    "/tmp/child-transcript.jsonl".into()
                )));
            }
            other => panic!("expected OpenTool, got {other:?}"),
        }
    }

    #[test]
    fn pre_invocation_zero_or_omitted_opens_turn_with_prompt_length_only() {
        for payload in [
            json!({
                "hookEventName": "PreInvocation",
                "conversationId": "c1",
                "invocationNum": 0,
                "initialNumSteps": 1,
                "lastUserInput": "secret prompt text"
            }),
            json!({
                "hookEventName": "PreInvocation",
                "conversationId": "c1",
                "lastUserInput": "secret prompt text"
            }),
            json!({
                "hookEventName": "PreInvocation",
                "conversationId": "c1",
                "invocationNum": null,
                "lastUserInput": "secret prompt text"
            }),
        ] {
            let parsed = Antigravity.parse(&payload).unwrap();
            match &parsed.ops[..] {
                [SpanOp::OpenTurn { attrs }] => {
                    assert!(attrs.contains(&("gently.invocation_num".into(), "0".into())));
                    assert!(attrs.contains(&(
                        "gently.prompt.bytes".into(),
                        "secret prompt text".len().to_string()
                    )));
                    assert!(!format!("{attrs:?}").contains("secret prompt text"));
                }
                other => panic!("expected OpenTurn, got {other:?}"),
            }
        }
    }

    #[test]
    fn follow_up_pre_and_post_invocation_are_turn_marks_without_prompt_length() {
        for (event, inv) in [("PreInvocation", 2), ("PostInvocation", 0)] {
            let parsed = Antigravity
                .parse(&json!({
                    "hookEventName": event,
                    "conversationId": "c1",
                    "invocationNum": inv,
                    "initialNumSteps": 7,
                    "lastUserInput": "secret prompt text"
                }))
                .unwrap();
            match &parsed.ops[..] {
                [SpanOp::Mark { name, attrs }] => {
                    assert_eq!(name, event);
                    assert!(attrs.contains(&("gently.invocation_num".into(), inv.to_string())));
                    assert!(attrs.contains(&("gently.initial_num_steps".into(), "7".into())));
                    assert!(!format!("{attrs:?}").contains("secret prompt text"));
                    assert!(!attrs.iter().any(|(k, _)| k == "gently.prompt.bytes"));
                }
                other => panic!("expected Mark, got {other:?}"),
            }
        }
    }

    #[test]
    fn pre_and_post_tool_use_pair_and_measure_content_without_leaking() {
        let pre = Antigravity
            .parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "c1",
                "stepIdx": 2,
                "toolCall": {
                    "id": "call_42",
                    "name": "run_command",
                    "args": {"CommandLine": "secret_cmd"}
                }
            }))
            .unwrap();
        match &pre.ops[..] {
            [SpanOp::OpenTool {
                tool_use_id,
                tool_name,
                attrs,
            }] => {
                assert_eq!(tool_use_id.as_deref(), Some("call_42"));
                assert_eq!(tool_name, "run_command");
                assert!(attrs.contains(&("gently.step_idx".into(), "2".into())));
                assert!(attrs.iter().any(|(k, _)| k == "gently.tool_input.bytes"));
                assert!(!format!("{attrs:?}").contains("secret_cmd"));
            }
            other => panic!("expected OpenTool, got {other:?}"),
        }

        let post_ok = Antigravity
            .parse(&json!({
                "hookEventName": "PostToolUse",
                "conversationId": "c1",
                "stepIdx": 2,
                "error": "",
                "result": "private tool stdout",
                "toolCall": {
                    "id": "call_42",
                    "name": "run_command",
                    "args": {"CommandLine": "secret_cmd"}
                }
            }))
            .unwrap();
        match &post_ok.ops[..] {
            [SpanOp::CloseTool {
                tool_use_id,
                tool_name,
                status,
                duration_ms,
                attrs,
            }] => {
                assert_eq!(tool_use_id.as_deref(), Some("call_42"));
                assert_eq!(tool_name, "run_command");
                assert_eq!(*status, Status::Ok);
                assert_eq!(*duration_ms, None);
                assert!(attrs.contains(&(
                    "gently.tool_response.bytes".into(),
                    "private tool stdout".len().to_string()
                )));
                assert!(!attrs.iter().any(|(k, _)| k == "gently.error.bytes"));
                assert!(!format!("{attrs:?}").contains("private tool stdout"));
                assert!(!format!("{attrs:?}").contains("secret_cmd"));
            }
            other => panic!("expected CloseTool, got {other:?}"),
        }

        let post_err = Antigravity
            .parse(&json!({
                "hookEventName": "PostToolUse",
                "conversationId": "c1",
                "stepIdx": 3,
                "error": "private failure trace",
                "toolCall": {"id": "call_43", "name": "read_file", "args": {}}
            }))
            .unwrap();
        match &post_err.ops[..] {
            [SpanOp::CloseTool { status, attrs, .. }] => {
                assert_eq!(*status, Status::Error(None));
                assert!(attrs.contains(&(
                    "gently.error.bytes".into(),
                    "private failure trace".len().to_string()
                )));
                assert!(!format!("{attrs:?}").contains("private failure trace"));
            }
            other => panic!("expected error CloseTool, got {other:?}"),
        }
    }

    #[test]
    fn stop_classifies_termination_reasons_and_rejects_unrecognized_strings() {
        let cases = [
            ("NO_TOOL_CALL", "", Status::Ok, true, false),
            ("INJECTED_RESPONSE", "", Status::Ok, true, false),
            ("TERMINAL_STEP_TYPE", "", Status::Ok, true, false),
            ("USER_CANCELED", "", Status::Unset, true, true),
            ("ERROR", "private stack", Status::Error(None), true, false),
            ("MAX_INVOCATIONS", "", Status::Error(None), true, false),
            (
                "MAX_FORCED_INVOCATIONS",
                "",
                Status::Error(None),
                true,
                false,
            ),
            (
                "MAX_TOKEN_BUDGET_EXCEEDED",
                "",
                Status::Error(None),
                true,
                false,
            ),
            ("TERMINAL_CUSTOM_HOOK", "", Status::Unset, true, false),
            (
                "TERMINAL_CUSTOM_HOOK",
                "blocked",
                Status::Error(None),
                true,
                false,
            ),
            ("PRIVATE_FREEFORM_REASON", "", Status::Unset, false, false),
            (
                "PRIVATE_FREEFORM_REASON",
                "boom",
                Status::Error(None),
                false,
                false,
            ),
        ];
        for (reason, err, expected_status, keep_reason, interrupted) in cases {
            let parsed = Antigravity
                .parse(&json!({
                    "hookEventName": "Stop",
                    "conversationId": "c1",
                    "executionNum": 1,
                    "terminationReason": reason,
                    "error": err,
                    "fullyIdle": true,
                    "continuationActive": false
                }))
                .unwrap();
            let expected_outcome = if interrupted {
                Settlement::Interrupted
            } else {
                Settlement::NoResult
            };
            match &parsed.ops[..] {
                [SpanOp::SettleTools {
                    pending: Pending::Turn,
                    outcome,
                    attrs: settle_attrs,
                }, SpanOp::CloseTurn { status, attrs }] => {
                    assert_eq!(*outcome, expected_outcome, "reason={reason}");
                    assert_eq!(
                        settle_attrs,
                        &vec![("gently.settled_by".into(), "Stop".into())]
                    );
                    assert_eq!(*status, expected_status, "reason={reason} err={err}");
                    assert_eq!(
                        attrs.contains(&("gently.termination_reason".into(), reason.into())),
                        keep_reason,
                        "reason={reason}"
                    );
                    assert_eq!(
                        attrs.contains(&("gently.interrupted".into(), "true".into())),
                        interrupted,
                        "reason={reason}"
                    );
                    assert!(attrs.contains(&("gently.execution_num".into(), "1".into())));
                    assert!(attrs.contains(&("gently.fully_idle".into(), "true".into())));
                    assert!(attrs.contains(&("gently.continuation_active".into(), "false".into())));
                    if !err.is_empty() {
                        assert!(
                            attrs.contains(&("gently.error.bytes".into(), err.len().to_string()))
                        );
                        assert!(!format!("{attrs:?}").contains(err));
                    }
                    if !keep_reason {
                        assert!(!format!("{attrs:?}").contains(reason));
                    }
                }
                other => panic!("expected CloseTurn, got {other:?}"),
            }
        }
    }

    #[test]
    fn empty_prompt_and_assistant_strings_do_not_emit_byte_lengths() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "PreInvocation",
                "conversationId": "c1",
                "invocationNum": 0,
                "lastUserInput": "   \n "
            }))
            .unwrap();
        assert!(matches!(
            &parsed.ops[..],
            [SpanOp::OpenTurn { attrs }]
                if !attrs.iter().any(|(k, _)| k == "gently.prompt.bytes")
        ));

        let stop = Antigravity
            .parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "c1",
                "lastAssistantMessage": "hello from stop"
            }))
            .unwrap();
        assert!(matches!(
            &stop.ops[..],
            [SpanOp::SettleTools { .. }, SpanOp::CloseTurn { attrs, .. }]
                if attrs.contains(&("gently.assistant.bytes".into(), "15".into()))
        ));
    }

    #[test]
    fn unknown_event_becomes_mark() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "FutureAntigravityEvent",
                "conversationId": "c1"
            }))
            .unwrap();
        assert!(matches!(
            &parsed.ops[..],
            [SpanOp::Mark { name, .. }] if name == "FutureAntigravityEvent"
        ));
    }

    #[test]
    fn empty_or_missing_tool_name_defaults_to_unknown() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "PreToolUse",
                "conversationId": "c1",
                "toolCall": {"name": ""}
            }))
            .unwrap();
        assert!(
            matches!(&parsed.ops[..], [SpanOp::OpenTool { tool_name, .. }] if tool_name == "unknown")
        );
    }

    #[test]
    fn child_stop_emits_touch_agent_op() {
        let parsed = Antigravity
            .parse(&json!({
                "hookEventName": "Stop",
                "conversationId": "child-conv",
                "rootConversationId": "root-conv",
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true,
                "continuationActive": false
            }))
            .unwrap();
        assert_eq!(parsed.session_id, "root-conv");
        assert_eq!(parsed.agent_id.as_deref(), Some("child-conv"));
        assert!(matches!(
            &parsed.ops[..],
            [
                SpanOp::SettleTools { .. },
                SpanOp::CloseTurn { status: Status::Ok, .. },
                SpanOp::TouchAgent { agent_id, status: Status::Ok, .. }
            ] if agent_id == "child-conv"
        ));
    }
}
