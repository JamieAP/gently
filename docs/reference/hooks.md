# Harness hooks

This table describes the adapters and default registrations shipped in this
checkout. Synthetic fixtures exercise selected payloads and lifecycle cases;
they do not establish compatibility with every release or desktop integration.
See the [checked compatibility baseline](compatibility.md) when upgrading.

The [Claude hook reference](https://code.claude.com/docs/en/hooks),
[Codex hook documentation](https://learn.chatgpt.com/docs/hooks) and
[Antigravity hook documentation](https://antigravity.google/docs/hooks) describe their
respective products. Re-run `gently init --claude`, `gently init --codex` or
`gently init --antigravity` after
updating Gently to register newly supported events, then restart the agent.
Codex registrations also require the agent's hook trust step.

## Installed mappings

| Action | Claude Code | Codex | Antigravity |
| --- | --- | --- | --- |
| Session open/close | `SessionStart` / `SessionEnd` | `SessionStart` / `SessionEnd` | `SessionStart` / — |
| Model response and token usage | `Stop`, `StopFailure` and `SessionEnd` read new lines of `transcript_path` (and catch up subagent transcripts already being read); `SubagentStop` reads `agent_transcript_path`. Each assistant message becomes one `model_request` span keyed by `message.id` and the line's own `sessionId` (so a forked session's copied lines are the original session's spans), at the line's timestamp, under that session or subagent, stamped with the `gently.turn_id` of the turn running at the line's own timestamp (none for a line older than every turn Gently has seen), with `gently.usage.*` (input, output, cache read, cache creation 5m/1h, thinking, web search/fetch), `gently.model`, `gently.request_id` and `gently.stop_reason`. At most 16 MiB and 256 responses per transcript per event, queued in rows separate from the event's own. Only with `capture_usage = true` (off by default; `gently init --claude` turns it on). | `PostModelRequest` (Codex 0.172.0+, registered `async`) emits one `model_request` span per response attempt, keyed by `request_id` and `attempt_number`, in its turn. It carries `gently.usage.*` token counts, `gently.model`, `gently.response_id`, `gently.request_kind`, `gently.request_status` and an error byte length; completed is ok, failed is error, cancelled is unset. | `PostInvocation` and `Stop` read new lines of `transcriptPath` (and root `Stop` catches up tracked subagent transcripts). Each `PLANNER_RESPONSE` and `CHECKPOINT` compaction line becomes one `model_request` span keyed by `ag:<conversation_id>:<step_index>`, under the root session or child `agent:<conversation_id>`, stamped with `gently.turn_id` from local turn starts, carrying `gently.usage.input_tokens` (uncached), `gently.usage.cache_read_input_tokens`, `gently.usage.output_tokens` (inclusive of thinking), `gently.model`, `gently.response_id`, `gently.step_index`, and `gently.request_kind = "compaction"` for checkpoints. Bounded to 16 MiB / 256 responses per event. Only with `capture_usage = true` (off by default; `gently init --antigravity` turns it on). |
| Turn open/close | `UserPromptSubmit` / `Stop` | `UserPromptSubmit` / `Stop` | `PreInvocation` (`invocationNum == 0`; suppresses stale `lastUserInput` on reactive `SYSTEM_MESSAGE` wakeups when `capture_raw_values = true`) / `Stop` (reads tail of `transcriptPath` / `transcript_full.jsonl` for `gently.assistant` when `capture_raw_values = true`) |
| Failed or interrupted turn | `StopFailure` closes with error status. | `Interrupt` closes with unset status and an interruption attribute. | `Stop` maps `ERROR` / limit reasons to error status and `USER_CANCELED` to unset status with `gently.interrupted = "true"`. |
| Tool open/close | `PreToolUse` / `PostToolUse`; `PostToolUseFailure` closes with error status. | `PreToolUse` / `PostToolUse` | `PreToolUse` / `PostToolUse` (non-empty `error` closes with error status) |
| Tool settlement | `PermissionDenied`, `PostToolBatch`, `Stop`, `StopFailure`, `SubagentStop` and `SessionEnd` close invocations still open without a result hook. | `Stop`, `Interrupt`, `SubagentStop` and `SessionEnd` do the same. | `Stop` closes invocations still open in the turn without a result hook (`USER_CANCELED` settles as interrupted). |
| Subagent open/close | `SubagentStart` / `SubagentStop` | `SubagentStart` / `SubagentStop` | Child conversations with `rootConversationId != conversationId` scope under `agent:<conversationId>` in the root trace. |
| Compaction markers | `PreCompact`, `PostCompact` | `PreCompact`, `PostCompact` | — |
| Turn markers | `PermissionRequest`, `PermissionDenied`, `PostToolBatch`, `PreSkillShellCommand`, `UserPromptExpansion`, `TaskCreated`, `TaskCompleted`, `Elicitation`, `ElicitationResult` | `PermissionRequest` | Follow-up `PreInvocation` (`invocationNum > 0`), `PostInvocation` |
| Context markers | `Setup`, `Notification`, `InstructionsLoaded`, `ConfigChange`, `CwdChanged`, `DirectoryAdded`, `FileChanged`, `MessageDisplay`, `TeammateIdle`, `PreModelSwitch`, `PostModelSwitch` | — | — |

A turn marker attaches to the current or inferred turn. Context markers attach
to the session or executing subagent without inventing a turn. Unknown events
become turn markers if explicitly wired. Every successfully processed event
also emits an immutable `hook:<Event>` receipt with a complete payload byte length,
except instant markers, whose own span carries `gently.hook_payload.bytes`.
Opt-in encrypted capture and explicit reader resolution can retain and return
that normalized JSON.
Init registers 32 Claude, 13 Codex and 6 Antigravity events. Claude worktree create/remove
handlers are intentionally excluded because they replace Git operations.

Claude and Codex adapters require string `session_id` and `hook_event_name` fields;
Antigravity requires camelCase string `conversationId` and `hookEventName` fields. Other
missing fields may degrade correlation rather than reject the event. Malformed
JSON or missing required fields cannot produce a normal span record; the hook
contains processing errors, so its exit code is not a capture check.

## Turns and subagent execution

Claude `prompt_id` and Codex `turn_id` identify turns when present. Without them,
Gently uses local counters and synthesizes scoped `turn:<n>` (or `agent:<id>:turn:<n>`) `gently.turn_id` values.
A first reference to an unseen prompt/turn ID can emit a `TurnInferred` parent;
see [Trace model](../concepts/trace-model.md#inferred-turns-and-resumes).

For ordinary Claude events, a nonempty `agent_id` identifies the executing
subagent. The Codex adapter applies that context to prompt, tool, permission,
stop and compaction events. Both keep subagent work within the root session's
trace. Lifecycle events use `agent_id` differently: it identifies the child
being opened or closed. A missing or empty lifecycle agent ID produces a marker
rather than an invented subagent span.

### Subagent parentage

On `SubagentStart`, parent selection depends on the payload and local state:

- A supplied `tool_use_id` links to that open tool when exactly one match exists
  across the root session's main and subagent scopes.
- A missing or ambiguous match falls back to a tool ID in the root scope. That
  parent can be absent from the collected trace.
- Without `tool_use_id`, the subagent attaches to a root turn, inferred from a
  supplied prompt/turn ID when needed.

A matching local open record supplies parentage on close. If that record is
missing but the child's scope recorded activity, the close falls back to turn
parentage. Claude also sends `SubagentStop` for internal loops that never fire
`SubagentStart` and run no hooked tools; with neither an open record nor scope
activity, Gently adds no agent span and keeps only the `hook:SubagentStop`
receipt. If a real subagent's `SubagentStop` is processed before its
`SubagentStart` (separate hook processes can race), the stop is treated the
same way and the later start leaves a provisional agent span that nothing
closes; its tools and receipts are unaffected. These fallbacks preserve a
record but cannot always recover nested caller context from incomplete payloads.

## Status and content handling

Tool aggregates retain the supplied invocation ID in `gently.tool_use_id`, so
the collector's `tool_use_id` query column can correlate opens and closes.
Missing or empty IDs use the documented tool-name fallback; an empty subagent
caller ID uses turn parentage instead of inventing a tool reference.
Permission markers retain namespaced `gently.hook.tool_name` and
`gently.hook.tool_use_id` metadata plus an input byte length. They are observations,
so they do not add tool executions to usage or duration rollups. Historical
permission markers remain queryable and are also excluded from those rollups.

Claude `PostToolUse` maps to success; `PostToolUseFailure` maps to error.
Antigravity `PostToolUse` maps a non-empty `error` field to error and empty/absent
`error` to success (measuring `toolCall.args`, `result` and `error` as byte lengths
without parsing shell exit text in `result`). Codex
opaque tool results remain unset. A Codex tool named with the `mcp__` prefix and
a structured result containing a `content` array is treated as an MCP result:
boolean `isError: true` means error; false or absent means success. Malformed
`isError` values remain unset. Arbitrary shell output is not interpreted as a
success or failure signal. Codex 0.172.0 sends a shell command's `PostToolUse`
with its output text only, never its exit code, so a non-zero exit stays unset;
a call whose handler fails sends no `PostToolUse` and is settled at turn end.

Claude batch events create one marker instead of repeating individual tool
closes; only an id still open after the batch's own result hooks is settled.
See [settled tools](../concepts/trace-model.md#settled-tools) for every
settling event and status. Content-bearing tool diagnostics, API failure details, compaction and
batch values emit byte lengths and can be retained only as encrypted raw
fields. Public content hashes are not emitted. Recognized error categories and selected lifecycle
metadata may remain readable; freeform details are not raw status text.

Encrypted capture and reader resolution are independent of
these adapter mappings. Read [Security and privacy](../concepts/security-and-privacy.md)
before enabling raw content options.

## Implementation references

- [Claude adapter and fixtures](https://github.com/JamieAP/gently/blob/main/crates/gently-harness/src/claude.rs)
- [Codex adapter and fixtures](https://github.com/JamieAP/gently/blob/main/crates/gently-harness/src/codex.rs)
- [Antigravity adapter and fixtures](https://github.com/JamieAP/gently/blob/main/crates/gently-harness/src/antigravity.rs)
- [Stateful span application](https://github.com/JamieAP/gently/blob/main/crates/gently-harness/src/apply.rs)
- [Default hook registration](https://github.com/JamieAP/gently/blob/main/crates/gently-cli/src/cmd_init.rs)
