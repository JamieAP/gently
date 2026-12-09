# Upstream asks (S9): drafts, not filed

**Status:** drafts for the owner to review and file, or not. Nothing here has
been posted, filed or sent to anyone. Each draft is self-contained so it can
be pasted as an issue; reproductions use invented values only.

**Checked before drafting (30 November / 1 December 2026):**

| Ask | Harness and version checked | Already satisfied? |
| --- | --- | --- |
| 1. Exit code in shell `PostToolUse` | Codex `rust-v0.172.0` (latest stable, 24 Nov) and `main` at `b0b5cfc` (30 Nov; `rust-v0.174.0-alpha.10`); hooks docs at learn.chatgpt.com/docs/hooks | No. `ExecCommandToolOutput::post_tool_use_response` (`codex-rs/core/src/tools/context.rs`) returns the truncated output as a bare string; the exit code is only in the model-facing header. Generated schema `post-tool-use.command.input.schema.json` has no exit field. |
| 2. Agent identity on tool hooks of non-thread-spawn subagents | Same Codex versions | No. `thread_spawn_subagent_hook_context` (`codex-rs/core/src/hook_runtime.rs`) sets `agent_id`/`agent_type` only for `SubAgentSource::ThreadSpawn`; `Review`, `Compact`, `MemoryConsolidation` and `Other(..)` (guardian) get none. `main` adds `lifecycle_subagent_hook_context` for hosted workers, used by lifecycle events only, not tool hooks. Hook inputs have no `thread_id` field. |
| 3. `tool_use_id` on `PermissionRequest` | Claude Code 2.1.333 (latest, 30 Nov): hooks reference and CHANGELOG | No. The reference says PermissionRequest receives `tool_name` and `tool_input` "like PreToolUse hooks, but without `tool_use_id`". No changelog entry adds it. |
| 4. A result hook for refused calls | Claude Code 2.1.333 | No. `PostToolUseFailure` "doesn't fire for … a permission denial"; `PermissionDenied` "doesn't run when you deny a permission dialog". Changelog 2.1.329–2.1.333 adds no such event. |

Why these four: the 30 November capture audit (see the
[capture-completeness plan](2026-11-30-capture-completeness.md)) found tool
calls that end with no result in either harness. Gently now settles them by
inference at turn end (`no_result`, `not_executed`), which is honest but
loses the real outcome. Each ask below removes one inference.

---

## 1. Codex: include the exit code in `PostToolUse` for shell commands

**Problem.** A hook observing shell tool calls cannot tell a failed command
from a successful one. For `shell`, `exec_command`/unified exec and code-mode
`exec`, `PostToolUse.tool_response` is the command's output text only. The exit
code exists (the model sees "Process exited with code N" in its header) but is
not in the hook input. In one observed window, 3,059 of 3,102 tool failures
recorded in rollouts were non-zero shell exits that no hook could see.

**Minimal reproduction** (Codex 0.172.0, a `PostToolUse` command hook that
writes its stdin to a file):

1. Ask Codex to run `sh -c 'echo invented-output; exit 3'`.
2. The hook input is, in shape:

```json
{"hook_event_name": "PostToolUse", "session_id": "invented-session", "turn_id": "invented-turn",
 "tool_name": "Bash", "tool_use_id": "call_invented", "tool_input": {"command": "sh -c 'echo invented-output; exit 3'"},
 "tool_response": "invented-output\n", "cwd": "/invented/project", "model": "invented-model"}
```

3. Run the same command with `exit 0`: the hook input is identical except for
   ids. Nothing distinguishes the two.

**Requested change.** Add one optional field to the `PostToolUse` input for
command-executing tools, leaving `tool_response` unchanged:

```json
{"exit_code": 3}
```

`exit_code`: integer when the process exited; `null` when it was killed by a
signal or its status is unknown (optionally with `"signal": "SIGTERM"`). Omit it
for tools that run no process. A `duration_ms` beside it would also let hooks
stop inferring duration from hook timing.

**Why it matters.** Hooks are the supported observation surface; without the
field every observer must either parse output text (fragile, locale- and
tool-dependent) or read the rollout file (an internal, compressed format whose
inner code-mode call ids are absent). The value is already computed; this only
passes it through.

---

## 2. Codex: identify the agent on tool hooks fired inside non-thread-spawn subagents

**Problem.** Tool hooks (`PreToolUse`, `PostToolUse`, `PermissionRequest`)
fired inside a review, compaction, memory-consolidation or guardian subagent
carry the parent's `session_id` and no `agent_id`/`agent_type`, so an observer
files the subagent's tool calls under the main thread. Only thread-spawned
subagents are identified.

**Minimal reproduction** (Codex 0.172.0, `PreToolUse` hook writing stdin):

1. Start `/review` on a repository with an invented change, so the review
   subagent runs a shell command.
2. The review's tool hook input has `"session_id": "invented-parent-session"`
   and no `agent_id`, `agent_type` or thread field, identical in shape to a
   main-thread call.
3. A thread-spawned subagent's call, by contrast, carries
   `"agent_id": "invented-child-thread", "agent_type": "worker"`.

**Requested change.** Populate the existing optional fields for every
subagent source, not only `ThreadSpawn`:

```json
{"agent_id": "<the subagent's thread id>", "agent_type": "review"}
```

with `agent_type` naming the source (`review`, `compact`,
`memory_consolidation`, or the `Other(..)` name such as the guardian
reviewer). If exposing those ids is undesirable, a single
`"subagent_source": "review"` without an id would still let observers keep the
calls apart.

**Why it matters.** Attribution: per-agent cost, failure and duration
breakdowns are wrong while internal subagents' calls look like the user's main
thread. The fields already exist in the schema; only their population
condition changes.

---

## 3. Claude Code: include `tool_use_id` in the `PermissionRequest` hook input

**Problem.** `PermissionRequest` names the tool and its input but not the
call. An observer cannot tie a permission prompt to the `PreToolUse` that
preceded it or the outcome that follows, except by guessing from tool name and
input, which is ambiguous when the same call is made twice.

**Minimal reproduction** (Claude Code 2.1.333, hooks on `PreToolUse` and
`PermissionRequest` writing stdin, default permission mode):

1. Ask Claude to run `echo invented` twice in one turn.
2. Each `PreToolUse` carries `"tool_use_id": "toolu_invented_1"` / `"…_2"`.
3. Each `PermissionRequest` carries `"tool_name": "Bash", "tool_input":
   {"command": "echo invented"}, "permission_suggestions": [...]` and no
   `tool_use_id`; the two prompts are indistinguishable.

**Requested change.** Add the field the other tool events already carry:

```json
{"tool_use_id": "toolu_invented_1"}
```

**Why it matters.** It makes the permission prompt joinable to its call, so
time spent waiting for approval and the approval outcome can be attributed to
the right call. The id is known when the prompt is raised.

---

## 4. Claude Code: a hook event when a call is refused at a permission prompt

**Problem.** When the user refuses a tool call in the permission dialog, the
call fires `PreToolUse` and `PermissionRequest` and then no result event:
`PostToolUse` and `PostToolUseFailure` do not fire, and `PermissionDenied`
fires only for auto-mode classifier denials. The id appears afterwards only
inside `PostToolBatch.tool_calls`, with no statement of what happened to it.
Calls rejected before `PreToolUse` (a `deny` rule) leave no per-call trace at
all. In one observed window about 80% of refused calls had no result event.

**Minimal reproduction** (Claude Code 2.1.333, hooks on `PreToolUse`,
`PermissionRequest`, `PostToolUse`, `PostToolUseFailure`, `PermissionDenied`
and `PostToolBatch` writing stdin, default permission mode):

1. Ask Claude to run `touch /invented/file`; answer "No" in the dialog.
2. Observed events: `PreToolUse` (`tool_use_id: "toolu_invented"`),
   `PermissionRequest` (no id), then `PostToolBatch` listing
   `toolu_invented`. No `PostToolUseFailure`, no `PermissionDenied`.

**Requested change.** Either fire `PostToolUseFailure` for refused calls with
a machine-readable reason, or extend `PermissionDenied` to every denial
source:

```json
{"hook_event_name": "PermissionDenied", "tool_use_id": "toolu_invented", "tool_name": "Bash",
 "denied_by": "user_dialog"}
```

with `denied_by` one of `user_dialog`, `deny_rule`, `pre_tool_use_hook`,
`auto_mode_classifier` (today's only case). For `deny_rule` and hook denials
the call may never have had a `PreToolUse`; the event would still name it.

**Why it matters.** A refused call is a definite outcome; without an event
observers must infer it at batch or turn end and cannot tell "refused" from
"lost". It is also the signal for tuning permission rules: which calls users
refuse, and how often.
