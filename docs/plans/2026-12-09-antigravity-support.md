# Google Antigravity Support — Specification & Implementation Plan

**Goal:** Add first-class Google Antigravity capture, installation, uninstallation, encrypted raw-value support, and MCP integration to Gently across all three Antigravity surfaces (Antigravity CLI `agy`, Antigravity 2.0 desktop app, and Antigravity IDE).

**Architecture:** Implement a pure `gently_harness::Antigravity` parser translating Antigravity's camelCase protojson hook payloads into Gently's existing `SpanOp` model, make `cmd_hook.rs` and `local_raw.rs` event-key agnostic via `Parsed.event_name`, add Antigravity's protojson stdout contract to `cmd_hook::run`, install/uninstall hooks and MCP into Antigravity's shared global configuration directory (`~/.gemini/config/hooks.json` and `~/.gemini/config/mcp_config.json`), and harden the collector metadata guard and public-repo sanity gate. No Cloudflare Worker D1 schema migration is required.

**Tech Stack:** Rust (`gently-harness`, `gently-cli`, `gently-store`), Cloudflare Worker TypeScript (`worker/src/otlp.ts`), Python (`scripts/public-repo-sanity.py`).

---

## 1. Research Findings: Antigravity Runtime Contract

Checked on 2026-12-09 against installed `agy 1.5.27`, bundled `agy-customizations` docs (`hooks.md`, `mcp_servers.md`, `plugins.md`), `conversations` skill, and official `antigravity.google` documentation.

### 1.1 Unified Global Configuration Paths

All three Antigravity surfaces — **Antigravity CLI (`agy`)**, **Antigravity 2.0 (Electron desktop app)**, and **Antigravity IDE** — share the same global customization root:

| Purpose | Path | Schema |
| --- | --- | --- |
| Global lifecycle hooks | `~/.gemini/config/hooks.json` | Top-level map of named hook sets -> event keys |
| Global MCP servers | `~/.gemini/config/mcp_config.json` | `{"mcpServers": {"<name>": {"command", "args", "env"}}}` |
| Workspace overrides (user-owned) | `<repo>/.agents/{hooks.json,mcp_config.json}` | Same schemas (not modified by `gently init`) |

*(Note: `~/.gemini/antigravity/`, `~/.gemini/antigravity-cli/`, and `~/.gemini/antigravity-ide/` are per-surface runtime data directories holding transcripts and artifacts; global user configuration lives in `~/.gemini/config/`.)*

### 1.2 Hook Configuration Format (`~/.gemini/config/hooks.json`)

Antigravity's `hooks.json` differs structurally from both Claude Code (`~/.claude/settings.json`) and Codex (`~/.codex/config.toml`):

1. **Named hook sets at the root** (no outer `"hooks"` object): each top-level key is a hook name (e.g., `"gently"`). Multiple named hooks are merged and run sequentially. Each named hook supports an optional `"enabled": false` toggle.
2. **Two event shapes**:
   - **Flat handler arrays** (no `matcher`, no nested `"hooks"` wrapper) for `SessionStart`, `PreInvocation`, `PostInvocation`, and `Stop`.
   - **Matcher-grouped arrays** (`[{"matcher": "<regex>", "hooks": [...]}]`) for `PreToolUse` and `PostToolUse`. `"matcher": "*"` or `""` matches all tools.
3. **Handler object**: `{"type": "command", "command": "...", "timeout": 30}` (`type` defaults to `"command"`, `timeout` defaults to `30` seconds). Commands run via `sh -c` on Unix (`cmd /c` on Windows) with cwd set to the directory containing `hooks.json` (not the agent's workspace cwd).
4. **Synchronous execution**: Hooks run synchronously on the agent loop's critical path (no async hook mode). Gently's fast local SQLite enqueue + detached exporter matches this well.

### 1.3 Hook Stdin Payload Contract (camelCase protojson)

Every Antigravity hook payload uses **camelCase** keys (Go `protojson` encoding):

- **Common fields on every event:**
  - `conversationId` (`string`) — unique session/conversation UUID
  - `hookEventName` (`string`) — event name as written in `hooks.json`
  - `cwd` (`string`) — agent's working directory (distinct from the hook process's cwd)
  - `workspacePaths` (`string[]`) — active workspace roots
  - `transcriptPath` (`string`) — product-specific path to `transcript.jsonl`
  - `artifactDirectoryPath` (`string`) — product-specific artifact directory
  - `modelName` (`string`) — active model ID or `"auto"`
  - `lastUserInput` (`string`) — **content-bearing** user prompt text (sent on every event!)
- **Event-specific fields (6 documented events):**
  1. `SessionStart`: common fields only. Fires once when a new session starts.
  2. `PreInvocation`: `invocationNum` (`int`, `0` at turn start, `1, 2, ...` before follow-up model calls after tool results), `initialNumSteps` (`int`). Fires before **every** model call.
  3. `PostInvocation`: `invocationNum` (`int`), `initialNumSteps` (`int`). Fires after tool calls finish for that invocation.
  4. `PreToolUse`: `toolCall: { id, name, args }`, `stepIdx` (`int`).
  5. `PostToolUse`: `toolCall: { id, name, args }`, `stepIdx` (`int`), `error` (`string`, present/non-empty if tool failed). **Note:** Antigravity intentionally does **not** pass tool stdout/results to `PostToolUse`.
  6. `Stop`: `executionNum` (`int`), `terminationReason` (`string`), `error` (`string`, present if errored), `fullyIdle` (`bool`), `continuationActive` (`bool`).
     Documented `terminationReason` enum values (with `EXECUTOR_TERMINATION_REASON_` prefix stripped):
     `NO_TOOL_CALL`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED`, `ERROR`, `USER_CANCELED`, `TERMINAL_STEP_TYPE`, `TERMINAL_CUSTOM_HOOK`, `INJECTED_RESPONSE`.

**Proto3 default-value caveat:** Standard `protojson` may omit zero-valued scalar fields (`invocationNum: 0`, `stepIdx: 0`, `executionNum: 0`, `error: ""`, `fullyIdle: false`, `continuationActive: false`) unless emitted explicitly. The parser must handle both explicit zero values and omitted defaults.

### 1.4 Hook Stdout Contract (Verified Empirically on `agy 1.5.27`)

Empirical Task 0 probes against live `agy 1.5.27` established:

- **Empty stdout (`""`) with exit `0` is the clean observational contract** across all 6 events: zero protojson warnings/errors in `agy`'s log, zero tool denials, and zero permission-policy bypass. Gently's hard invariant (`gently hook` writes nothing to stdout and always exits `0`) therefore holds identically for Claude Code, Codex, and Antigravity.
- Printing `{}` on `PreToolUse` **denies** tool calls (`tool call denied by pre-tool hook`) because `decision` unmarshals as `""`.
- Live `agy 1.5.27` payloads also include two fields beyond the minimal `hooks.md` examples:
  - `rootConversationId` on every event (matches `conversationId` on root sessions; scopes child subagent work under `agent:<conversationId>` inside the root trace when they differ).
  - `result` on `PostToolUse` (content-bearing string; measured as `gently.tool_response.bytes` and encrypted under `gently.tool_response` when raw capture is enabled). Note that `run_command` non-zero shell exits leave `error: ""` with exit output inside `result`, which Gently does not parse.

### 1.5 MCP Contract & Sandbox Interaction

- `~/.gemini/config/mcp_config.json` uses standard stdio transport (`command`, `args`, optional `env`) without a `"type": "stdio"` key.
- Both `gently hook` and `gently mcp` are spawned by the Antigravity Language Server outside the agent's terminal sandbox, so they retain access to `~/.gently/state.db` and `<runtime_dir>/query.sock`.
- Tokenless desktop/IDE/CLI queries through `gently export --watch --serve-queries` work out of the box via Gently's existing `QueryBroker`.

---

## 2. Decisions Flagged for Owner Review

| # | Decision | Recommendation | Alternative / Impact |
| --- | --- | --- | --- |
| D1 | **Turn-indexed queries (`gently turns` / `list_turns` / `get_turn` / `traces.turn_count`)** | Forward-compatibly parse native `turnId` / `promptId` when present; for counter-keyed turns (Antigravity today and pre-2.1.196 Claude), synthesize deterministic `gently.turn_id` (`turn:<n>` at root, `agent:<id>:turn:<n>` in subagents) in `apply.rs` and propagate it onto turn-scoped `hook:*` receipts so `gently turns`, `list_turns`, `get_turn`, and `traces.turn_count` work out of the box with zero Worker changes. | **Alternative:** Leave `gently.turn_id` omitted on counter turns (pure harness-supplied semantics), which leaves `turn_count: 0` and `list_turns: []` on large Antigravity sessions. |
| D2 | **`PreToolUse` stdout output** | Gate on Task 0 live probe against `agy 1.5.27` under `request-review` mode: emit the neutral JSON (`{}` or `{"decision":"allow"}`) proven to neither bypass permission prompts nor trigger protojson errors. | Emitting empty stdout (like Claude/Codex) risks noisy protojson parse errors in Antigravity logs or fail-closed blocks on older Antigravity versions. |
| D3 | **Install target: global config vs. plugin bundle** | Merge into `~/.gemini/config/hooks.json` (under `"gently"`) and `~/.gemini/config/mcp_config.json` (under `mcpServers.gently`), mirroring `--claude` and `--codex`. | **Alternative:** Install a plugin bundle at `~/.gemini/config/plugins/gently/`. Avoided because plugins may auto-namespace MCP tool names and leave state in `config.json`'s `plugins` map. |
| D4 | **Invocation rounds (`PreInvocation` / `PostInvocation`)** | `PreInvocation` (`invocationNum == 0` or omitted) -> `SpanOp::OpenTurn`; `PreInvocation` (`invocationNum > 0`) and `PostInvocation` -> `SpanOp::Mark` under the current turn. | **Alternative:** Add `OpenInvocation` / `CloseInvocation` to `SpanOp` to wrap each model+tool round as a nested span. Rejected for v1 to keep `session -> turn:N -> tool` tree shape identical across Claude, Codex, and Antigravity and avoid unnecessary `SpanOp`/waterfall changes. |

---

## 3. Specification

### 3.1 Identifiers & CLI Surface

- **Harness identifier (`Harness::name()`, `gently.harness`, collector `harness` column):** `"antigravity"`
- **CLI enum (`HarnessKind`):** `Antigravity` (`--harness antigravity`)
- **Commands updated:**
  - `gently init --antigravity [--resolve-raw-values]`
  - `gently uninstall --antigravity`
  - `gently hook --harness antigravity`
  - `gently capture --harness antigravity [--json]`
  - `gently traces --harness antigravity`, `gently spans --harness antigravity`
  - MCP tool schemas (`list_traces`, `sessions`, `search_spans`, `span_attr_keys`): document `antigravity` in `harness` filter descriptions.
- **Flag mutual exclusion:** `--claude`, `--codex`, and `--antigravity` form a mutually exclusive group on both `init` and `uninstall`.
  - `gently init` with no harness flag continues to default to `--claude` (backwards-compatible).
  - `gently uninstall` requires exactly one of `--claude`, `--codex`, or `--antigravity`.

### 3.2 `gently_harness::Parsed` Protocol-Agnostic Extension

Existing code in `crates/gently-cli/src/cmd_hook.rs` (lines 188, 306) and `crates/gently-cli/src/local_raw.rs` (lines 122, 173) reads `raw["hook_event_name"]` directly, which breaks for Antigravity's camelCase `"hookEventName"`.

- Add `pub event_name: String` to `gently_harness::Parsed`.
- Populate `event_name` in `ClaudeCode::parse`, `Codex::parse`, and `Antigravity::parse` from each harness's validated event field.
- Update `cmd_hook.rs` (`is_terminal_event`, `hook_receipt`) and `local_raw.rs` (`RawContext.event`, `duplicates_sealed_content`) to use `parsed.event_name` instead of reading `raw["hook_event_name"]`.
- Update `hook_receipt` in `cmd_hook.rs` so `gently.hook.tool_use_id` is also populated from `SpanOp::OpenTool { tool_use_id, .. } | SpanOp::CloseTool { tool_use_id, .. }` when not already present as a top-level snake_case key. (This ensures Antigravity's nested `toolCall.id` appears on `hook:PreToolUse` and `hook:PostToolUse` receipts.)

### 3.3 Antigravity Event & Attribute Mapping (`crates/gently-harness/src/antigravity.rs`)

**Required fields:**
- `hookEventName` (string, non-empty) -> `Parsed.event_name` (missing -> `HarnessError::MissingField("hookEventName")`)
- `conversationId` (string, non-empty) -> `Parsed.session_id` (missing -> `HarnessError::MissingField("conversationId")`)

**Common extracted context:**
- `cwd`: `str_field(raw, "cwd")` falling back to the first string element of `workspacePaths` if `cwd` is absent/empty, else `""`.
- `transcript_path`: `str_field(raw, "transcriptPath").filter(|s| !s.is_empty())`.
- `turn_id`: `str_field(raw, "turnId").or_else(|| str_field(raw, "promptId")).filter(|s| !s.is_empty())` (currently `None`; forward-compatible if Antigravity introduces a turn/prompt ID).
- `agent_id`: `None` (no subagent execution-context field in current schema).

**Common span attributes (`antigravity_attrs`):**
- `gently.event` = `<hookEventName>`
- `gently.model` = `modelName` (when present and non-empty)

**Per-event mapping:**

| Event | Condition | `SpanOp` | Status | Additional Attributes (No Raw Content) |
| --- | --- | --- | --- | --- |
| `SessionStart` | Always | `OpenSession` | `Unset` | *(common only)* |
| `PreInvocation` | `invocationNum` is `0`, absent, or `null` | `OpenTurn` | `Unset` | `gently.invocation_num` (if present or `"0"` when omitted), `gently.initial_num_steps` (if u64), `gently.prompt.bytes` (from `lastUserInput`, if string) |
| `PreInvocation` | `invocationNum > 0` (or non-u64 invalid value) | `Mark { name: "PreInvocation" }` | `Unset` | `gently.invocation_num` (if u64), `gently.initial_num_steps` (if u64) |
| `PostInvocation` | Always | `Mark { name: "PostInvocation" }` | `Unset` | `gently.invocation_num` (if u64), `gently.initial_num_steps` (if u64) |
| `PreToolUse` | Always | `OpenTool { tool_use_id: toolCall.id, tool_name: toolCall.name }` | `Unset` | `gently.tool_name`, `gently.step_idx` (if u64), `gently.tool_input.bytes` (if `toolCall.args` present) |
| `PostToolUse` | Always | `CloseTool { tool_use_id: toolCall.id, tool_name: toolCall.name, duration_ms: None }` | `Error(None)` if `error` is a non-empty string; else `Ok` | `gently.tool_name`, `gently.step_idx` (if u64), `gently.tool_input.bytes` (if `toolCall.args` present), `gently.error.bytes` (if `error` is a non-empty string) |
| `Stop` | Always | `CloseTurn` | See table below | `gently.execution_num` (if u64), `gently.termination_reason` (allowlisted enum only), `gently.interrupted = "true"` (when `USER_CANCELED`), `gently.fully_idle` (if bool), `gently.continuation_active` (if bool), `gently.error.bytes` (if `error` is a non-empty string) |
| Any other event | Always | `Mark { name: event }` | `Unset` | *(common only)* |

**`Stop` status & `terminationReason` allowlist:**

| `terminationReason` | Allowlisted? | Status | Notes |
| --- | --- | --- | --- |
| `NO_TOOL_CALL` | Yes | `Ok` (unless non-empty `error` -> `Error(None)`) | Normal turn completion |
| `INJECTED_RESPONSE` | Yes | `Ok` (unless non-empty `error` -> `Error(None)`) | Normal completion via injected response |
| `TERMINAL_STEP_TYPE` | Yes | `Ok` (unless non-empty `error` -> `Error(None)`) | Normal completion on terminal step |
| `USER_CANCELED` | Yes | `Unset` | Matches Codex `Interrupt`; sets `gently.interrupted = "true"` |
| `ERROR` | Yes | `Error(None)` | Execution failed |
| `MAX_INVOCATIONS` | Yes | `Error(None)` | Hit invocation limit |
| `MAX_FORCED_INVOCATIONS` | Yes | `Error(None)` | Hit forced-continuation limit |
| `MAX_TOKEN_BUDGET_EXCEEDED` | Yes | `Error(None)` | Hit token budget limit |
| `TERMINAL_CUSTOM_HOOK` | Yes | `Error(None)` if non-empty `error`, else `Unset` | Halted by a custom invocation hook |
| Absent / `null` | N/A | `Error(None)` if non-empty `error`, else `Ok` | Tolerant fallback |
| Unrecognized string | **No** (omitted from attrs) | `Error(None)` if non-empty `error`, else `Unset` | Never echo arbitrary strings into metadata |

**Privacy invariants:**
- `lastUserInput`, `toolCall.args`, and `error` are **never** stored verbatim in metadata attributes — only their byte lengths (`.bytes`).
- `lastUserInput` is measured **only** on turn-opening `PreInvocation` (`invocationNum == 0`) so it is neither redundantly re-sealed on every tool call nor attached to tool spans.
- `artifactDirectoryPath` and `workspacePaths` are omitted from span attributes (retained inside encrypted `gently.hook_payload` when raw capture is enabled).

### 3.4 Terminal Flush & Stdout Behavior (`cmd_hook.rs`)

- **Terminal event:** `HarnessKind::Antigravity => matches!(event, "Stop")` flushes the detached exporter unconditionally.
- **Stdout contract:** `gently hook` writes **nothing** to stdout and always exits `0` for all harnesses (`Claude`, `Codex`, and `Antigravity`), matching the Task 0 empirical verification against `agy 1.5.27`.
- `gently capture --harness antigravity` keeps strict supervisor behavior (optional `--json` receipt).

### 3.5 Encrypted Raw Values (`local_raw.rs` + `worker/src/otlp.ts`)

- `local_raw::extract_field`:
  - `"gently.prompt"` checks `&["prompt", "user_prompt", "user", "lastUserInput"]`.
  - `"gently.tool_input"` checks `raw.get("tool_input")` or `raw.get("toolCall").and_then(|tc| tc.get("args"))`.
  - `"gently.error"` already checks `&["error"]` (covers both `PostToolUse.error` and `Stop.error`).
  - `"gently.hook_payload"` already seals the entire normalized JSON payload verbatim.
- `worker/src/otlp.ts`:
  - Add `"lastUserInput"` and `"last_user_input"` to `RAW_FIELDS` as defense-in-depth against accidental metadata leakage.
- No changes needed to `gently-raw`, `gently-store`, `worker/src/d1.ts`, or D1 migrations.

### 3.6 Installation & Uninstallation (`cmd_init.rs`)

#### `gently init --antigravity [--resolve-raw-values]`

1. Ensures `~/.gently/config.toml` exists via `scaffold_config(&cfg)` (unchanged).
2. Ensures `~/.gemini` and `~/.gemini/config` exist as owner-only (`0o700`), non-symlink directories via `ensure_private_dir`.
3. Merges into `~/.gemini/config/hooks.json` atomically (temp sibling + rename, `0o600`), preserving all unrelated top-level named hooks and preserving existing keys (such as `"enabled"`) on `"gently"`:
   ```json
   {
     "gently": {
       "SessionStart": [
         { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
       ],
       "PreInvocation": [
         { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
       ],
       "PostInvocation": [
         { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
       ],
       "PreToolUse": [
         {
           "matcher": "*",
           "hooks": [
             { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
           ]
         }
       ],
       "PostToolUse": [
         {
           "matcher": "*",
           "hooks": [
             { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
           ]
         }
       ],
       "Stop": [
         { "type": "command", "command": "'/path/to/gently' hook --harness antigravity" }
       ]
     }
   }
   ```
   - Idempotent: re-running skips events that already contain the exact command and upgrades legacy-quoted commands for the same executable.
   - Returns count of newly added hook events and prints human status to `stderr` (never `stdout`).
4. Merges into `~/.gemini/config/mcp_config.json` atomically:
   ```json
   {
     "mcpServers": {
       "gently": {
         "command": "/path/to/gently",
         "args": ["mcp"]
       }
     }
   }
   ```
   - With `--resolve-raw-values`, sets `env.GENTLY_RESOLVE_RAW_VALUES = "1"`. Without it, removes `GENTLY_RESOLVE_RAW_VALUES` and drops `env` if empty (preserving any other user env vars and server keys).

#### `gently uninstall --antigravity`

1. Stages and validates both `~/.gemini/config/hooks.json` and `~/.gemini/config/mcp_config.json` before publishing any write.
2. Uses the shared `Ownership::{Managed, Lookalike, Foreign}` classifier with `managed_commands(&exe)` extended to include `hook --harness antigravity`.
3. Scans all top-level named hook entries in `hooks.json`:
   - For flat event arrays (`SessionStart`, `PreInvocation`, `PostInvocation`, `Stop`, or handler arrays without nested `"hooks"`), removes `Managed` handlers and counts `Lookalike` handlers as `retained`. Removes an event key if emptied by us.
   - For grouped event arrays (`PreToolUse`, `PostToolUse`, or group arrays with nested `"hooks"`), removes `Managed` handlers inside each group's `"hooks"`, counts `Lookalike` as `retained`, and removes a group only if we emptied it and it carries no extra user fields beyond `"hooks"` and an optional wildcard `"matcher": "*"`. Removes the event key if emptied by us.
   - Removes the top-level `"gently"` hook key if we removed handlers from it and the object is now empty.
4. Removes `mcpServers.gently` from `mcp_config.json` only when `classify_server` returns `Ownership::Managed`; counts `Lookalike` as `retained`.
5. Reports summary via `uninstall_summary(Harness::Antigravity, &counts)` pointing manual review to `~/.gemini/config/hooks.json and ~/.gemini/config/mcp_config.json`.

### 3.7 Public-Repository Sanity Gate (`scripts/public-repo-sanity.py`)

- Add `".gemini"` to `PRIVATE_DIRS`.
- Add `{"hookEventName", "conversationId"} <= keys` to `scan_structured` so captured Antigravity hook payloads cannot be accidentally committed.

### 3.8 Documented Fidelity Limits

- **No `SessionEnd` hook:** Session spans open provisionally on `SessionStart` and rely on collector `effective_end_unix_nano` over child spans (same as interrupted Claude/Codex sessions).
- **No tool output in `PostToolUse`:** Antigravity does not supply tool stdout/results to `PostToolUse`; `gently.tool_response` is not populated. Tool inputs (`toolCall.args`) and error diagnostics (`error`) are captured as byte lengths (and opt-in encrypted raw values).
- **No native turn ID:** Until Antigravity emits a turn/prompt identifier, turns are counter-keyed (`turn:1`, `turn:2`, ...) and carry synthetic `gently.turn_id` (`turn:<n>`, or `agent:<id>:turn:<n>` in subagents) alongside `gently.turn_ordinal`, enabling `gently turns`, `list_turns`, `get_turn`, and `traces.turn_count` on newly captured traces (wiping local SQLite state mid-session restarts the counter).
- **No native subagent lifecycle hooks:** Subagent calls appear as `invoke_subagent` tool spans in the parent trace; child conversations (if hooks fire inside them) are recorded under their own `conversationId` as separate traces.

---

## 4. Implementation Plan

### File Map

- **Create:** `crates/gently-harness/src/antigravity.rs`
- **Modify:**
  - `crates/gently-harness/src/lib.rs` (`Parsed.event_name`, export `Antigravity`)
  - `crates/gently-harness/src/claude.rs` (`event_name`)
  - `crates/gently-harness/src/codex.rs` (`event_name`)
  - `crates/gently-harness/src/apply.rs` (Antigravity lifecycle tests)
  - `crates/gently-cli/src/main.rs` (`HarnessKind::Antigravity`, `--antigravity` on `init`/`uninstall`, `--harness` help)
  - `crates/gently-cli/src/cmd_hook.rs` (dispatch, `parsed.event_name`, receipt `tool_use_id`, terminal flush, Antigravity stdout contract)
  - `crates/gently-cli/src/local_raw.rs` (`parsed.event_name`, `lastUserInput`, `toolCall.args`, unit tests)
  - `crates/gently-cli/src/cmd_init.rs` (`Harness::Antigravity`, `run_antigravity`, `uninstall_antigravity`, `~/.gemini/config` private dir handling, unit tests)
  - `crates/gently-cli/src/cmd_mcp.rs` (harness filter descriptions)
  - `crates/gently-cli/tests/init_args.rs`, `tests/init.rs`, `tests/hook.rs`, `tests/raw_roundtrip.rs`
  - `worker/src/otlp.ts`, `worker/test/worker.test.ts`, `worker/test/security.test.ts`
  - `scripts/public-repo-sanity.py`, `scripts/test_public_repo_sanity.py`
  - `README.md`, `docs/reference/{hooks,compatibility,cli,otel-format}.md`, `docs/concepts/trace-model.md`, `docs/guides/{installation-and-recovery,querying-and-mcp}.md`, `docs/getting-started/local-collector.md`

---

### Task 0: Empirical Runtime Probe Against Live `agy 1.5.27` (Prerequisite Gate)

Before writing hook stdout or parser edge-case code, run a controlled, temporary probe using a minimal throwaway hook script in an isolated test workspace (`.agents/hooks.json`) with `agy -p`:

- [ ] **Step 1:** Verify `PreToolUse` stdout behavior under `request-review` mode (NOT `--dangerously-skip-permissions`):
  - Test empty stdout `""`, `{}` and `{"decision":"allow"}` against a command that normally triggers a permission prompt.
  - Record: (a) whether each causes a protojson warning/error in `agy`'s log, (b) whether any blocks the tool call, and (c) whether `{"decision":"allow"}` bypasses the user prompt or delegates to the normal policy.
- [ ] **Step 2:** Capture field shapes (in a temporary `/tmp` file, never committed) for all 6 events (`SessionStart`, `PreInvocation`, `PostInvocation`, `PreToolUse`, `PostToolUse`, `Stop`) during a 2-turn prompt that triggers both a succeeding tool call, a failing tool call, and an MCP tool call:
  - Confirm whether `invocationNum: 0`, `stepIdx: 0`, `executionNum: 0`, and `error: ""` are emitted or omitted in protojson.
  - Confirm `"matcher": "*"` fires for both built-in tools (e.g., `run_command`, `read_file`) and MCP tools.
  - Confirm exact `PostToolUse` `error` representation on failure vs success.
  - Check whether any undocumented fields (such as `parentConversationId`, `turnId`, or `durationMs`) appear in live payloads or subagent invocations.
- [ ] **Step 3:** Register the existing `gently mcp` binary temporarily via `~/.gemini/config/mcp_config.json` (or `agy mcp add`) and verify `agy mcp list` and a live tool call (`response_fields` / `list_traces`) complete the JSON-RPC handshake (`PROTOCOL_VERSION = "2025-06-18"`).
- [ ] **Step 4:** Remove temporary probe files and update Section 1.4 / Section 3.4 of this spec with the verified stdout decision and any observed payload deltas.

---

### Task 1: Make `gently_harness::Parsed` Carry `event_name`

**Files:**
- Modify: `crates/gently-harness/src/lib.rs`, `crates/gently-harness/src/claude.rs`, `crates/gently-harness/src/codex.rs`
- Modify: `crates/gently-cli/src/cmd_hook.rs`, `crates/gently-cli/src/local_raw.rs`

- [ ] **Step 1:** Add `pub event_name: String` to `Parsed` in `crates/gently-harness/src/lib.rs`.
- [ ] **Step 2:** Populate `event_name: event_owned` in `ClaudeCode::parse` and `Codex::parse` (including early-return branches for `SubagentStart`/`SubagentStop` without `agent_id`).
- [ ] **Step 3:** Update `cmd_hook.rs` (`is_terminal_event` call site and `hook_receipt`) and `local_raw.rs` (`duplicates_sealed_content` and `RawContext.event`) to read `parsed.event_name` instead of `raw["hook_event_name"]`.
- [ ] **Step 4:** In `cmd_hook.rs::hook_receipt`, also extract `gently.hook.tool_use_id` from `SpanOp::OpenTool { tool_use_id, .. } | SpanOp::CloseTool { tool_use_id, .. }` if not already added.
- [ ] **Step 5:** Run `cargo test -p gently-harness -p gently-cli` and verify all existing tests pass without behavior change.

---

### Task 2: Implement `gently_harness::Antigravity` Adapter

**Files:**
- Create: `crates/gently-harness/src/antigravity.rs`
- Modify: `crates/gently-harness/src/lib.rs`, `crates/gently-harness/src/apply.rs`

- [ ] **Step 1:** Write unit tests in `crates/gently-harness/src/antigravity.rs` covering:
  - Missing `hookEventName` or `conversationId` -> `HarnessError::MissingField`.
  - `SessionStart` -> `OpenSession` with `gently.model`, `transcript_path`, `cwd` (and `workspacePaths[0]` fallback when `cwd` absent).
  - `PreInvocation` with `invocationNum: 0`, omitted `invocationNum`, and `invocationNum: null` -> `OpenTurn` with `gently.prompt.bytes` (never containing prompt text!), `gently.invocation_num`, `gently.initial_num_steps`.
  - `PreInvocation` with `invocationNum: 1` (and malformed `invocationNum: "bad"`) -> `Mark { name: "PreInvocation" }` without `gently.prompt.bytes`.
  - `PostInvocation` -> `Mark { name: "PostInvocation" }` with `gently.invocation_num` and `gently.initial_num_steps`.
  - `PreToolUse` -> `OpenTool` with `toolCall.id`, `toolCall.name`, `gently.step_idx`, `gently.tool_input.bytes` (never containing arg values!).
  - `PostToolUse` with no `error` and with `error: ""` -> `CloseTool` with `Status::Ok` and no `gently.error.bytes`.
  - `PostToolUse` with non-empty `error` -> `CloseTool` with `Status::Error(None)` and `gently.error.bytes` (never containing error text!).
  - `Stop` for every allowlisted `terminationReason` (`NO_TOOL_CALL`, `INJECTED_RESPONSE`, `TERMINAL_STEP_TYPE`, `USER_CANCELED`, `ERROR`, `MAX_INVOCATIONS`, `MAX_FORCED_INVOCATIONS`, `MAX_TOKEN_BUDGET_EXCEEDED`, `TERMINAL_CUSTOM_HOOK`), plus unrecognized `terminationReason` (omitted from attrs!), plus `Stop` with non-empty `error`, `fullyIdle`, `continuationActive`, `executionNum`.
  - Unknown future event -> `Mark { name: event }`.
  - Forward-compatible `turnId` / `promptId` extraction when present and non-empty.
- [ ] **Step 2:** Implement `Antigravity` in `crates/gently-harness/src/antigravity.rs` and export `pub use antigravity::Antigravity;` from `crates/gently-harness/src/lib.rs`.
- [ ] **Step 3:** Add end-to-end `apply()` tests in `crates/gently-harness/src/apply.rs`:
  - Full Antigravity lifecycle: `SessionStart` -> `PreInvocation(0)` -> `PreToolUse` -> `PostToolUse` -> `PostInvocation(0)` -> `PreInvocation(1)` -> `PostInvocation(1)` -> `Stop` produces connected `session -> turn:1 -> {tool, PostInvocation, PreInvocation, PostInvocation}` tree with accurate durations and statuses.
  - Missed `PreInvocation(0)` (`PreToolUse` arrives first) infers `turn:0`, then next `PreInvocation(0)` opens `turn:1`.
  - Second turn opens `turn:2` cleanly after `Stop`.
- [ ] **Step 4:** Run `cargo test -p gently-harness`.

---

### Task 3: Wire CLI Hook, Capture & Encrypted Raw Extraction

**Files:**
- Modify: `crates/gently-cli/src/main.rs`
- Modify: `crates/gently-cli/src/cmd_hook.rs`
- Modify: `crates/gently-cli/src/local_raw.rs`

- [ ] **Step 1:** Add `Antigravity` variant to `HarnessKind` in `crates/gently-cli/src/main.rs`.
- [ ] **Step 2:** In `crates/gently-cli/src/cmd_hook.rs`:
  - Map `HarnessKind::Antigravity => &Antigravity`.
  - Add `HarnessKind::Antigravity => matches!(event, "Stop")` in `is_terminal_event`.
  - Implement Antigravity's verified stdout response (from Task 0) in `cmd_hook::run(harness)` so it writes the neutral JSON object even when `process()` errors or panics, while keeping stdout strictly empty for `Claude` and `Codex`.
- [ ] **Step 3:** In `crates/gently-cli/src/local_raw.rs`:
  - Extend `extract_field()` for `"gently.prompt"` (`"lastUserInput"`) and `"gently.tool_input"` (`toolCall.args`).
  - Add unit tests verifying extraction of `lastUserInput`, `toolCall.args`, `error`, and full `gently.hook_payload` from Antigravity payloads.
- [ ] **Step 4:** Run `cargo test -p gently-cli --bin gently`.

---

### Task 4: Implement `gently init --antigravity` & `gently uninstall --antigravity`

**Files:**
- Modify: `crates/gently-cli/src/main.rs`
- Modify: `crates/gently-cli/src/cmd_init.rs`
- Modify: `crates/gently-cli/src/cmd_mcp.rs`

- [ ] **Step 1:** Update `Command::Init` and `Command::Uninstall` in `main.rs` to add `--antigravity` with 3-way mutual exclusion across `--claude`, `--codex`, `--antigravity` (preserving default `--claude` on `init` and requiring one flag on `uninstall`). Update `--harness` docstrings on `Traces` and `Spans` and MCP `tool_specs()` in `cmd_mcp.rs`.
- [ ] **Step 2:** In `crates/gently-cli/src/cmd_init.rs`:
  - Add `Harness::Antigravity` with `review_paths() -> "~/.gemini/config/hooks.json and ~/.gemini/config/mcp_config.json"`.
  - Extend `managed_commands(exe)` to include `hook --harness antigravity` (current and legacy quoting).
  - Update `write_json` to ensure `~/.gemini` and `~/.gemini/config` via `ensure_private_dir` (validating both directory levels against symlinks).
  - Define `ANTIGRAVITY_FLAT_EVENTS` (`SessionStart`, `PreInvocation`, `PostInvocation`, `Stop`) and `ANTIGRAVITY_TOOL_EVENTS` (`PreToolUse`, `PostToolUse`).
  - Implement `run_antigravity(resolve_raw_values)`, `install_antigravity_hooks`, `install_antigravity_mcp`.
  - Implement `uninstall_antigravity` and `remove_antigravity_hooks` (stage-and-validate both files before writing; handle both flat and grouped event arrays; remove emptied `"gently"` group/object cleanly; retain lookalikes and unrelated user hooks/keys).
- [ ] **Step 3:** Add unit tests in `cmd_init.rs` covering:
  - Fresh install creates valid `~/.gemini/config/hooks.json` (flat + grouped structures) and `~/.gemini/config/mcp_config.json` (no `"type": "stdio"`).
  - Preserves unrelated top-level named hooks (`"lint-checker"`), user keys on `"gently"` (e.g., `"enabled": false`), and unrelated `mcpServers`.
  - Idempotent re-run adds 0 hooks and upgrades legacy quoting.
  - `--resolve-raw-values` toggles `env.GENTLY_RESOLVE_RAW_VALUES` without clobbering other env vars.
  - `uninstall --antigravity` removes only exact managed handlers/server, retains lookalikes with accurate counts, removes emptied `"gently"` entry, and preserves `~/.gently` state.
- [ ] **Step 4:** Run `cargo test -p gently-cli --bin gently`.

---

### Task 5: Worker Guard & Public-Repo Sanity Gate

**Files:**
- Modify: `worker/src/otlp.ts`, `worker/test/worker.test.ts`, `worker/test/security.test.ts`
- Modify: `scripts/public-repo-sanity.py`, `scripts/test_public_repo_sanity.py`

- [ ] **Step 1:** Add `"lastUserInput"` and `"last_user_input"` to `RAW_FIELDS` in `worker/src/otlp.ts`.
- [ ] **Step 2:** Add worker tests confirming `harness: "antigravity"` ingestion/query filtering works and `gently.lastUserInput` / `lastUserInput` metadata is rejected with HTTP 400.
- [ ] **Step 3:** Run `cd worker && npm test && npm run typecheck`.
- [ ] **Step 4:** Add `".gemini"` to `PRIVATE_DIRS` and `{"hookEventName", "conversationId"} <= keys` to `scan_structured` in `scripts/public-repo-sanity.py`, with unit tests in `scripts/test_public_repo_sanity.py`.
- [ ] **Step 5:** Run `python3 -m unittest scripts/test_public_repo_sanity.py`.

---

### Task 6: CLI Integration Tests

**Files:**
- Modify: `crates/gently-cli/tests/init_args.rs`
- Modify: `crates/gently-cli/tests/init.rs`
- Modify: `crates/gently-cli/tests/hook.rs`
- Modify: `crates/gently-cli/tests/raw_roundtrip.rs`

- [ ] **Step 1:** Extend `tests/init_args.rs` to test all conflicting flag pairs for `init` and `uninstall` (`--claude --antigravity`, `--codex --antigravity`, `--claude --codex --antigravity`) and ensure no files under `.claude`, `.codex`, `.gemini`, or `.gently` are created on failure.
- [ ] **Step 2:** Extend `tests/init.rs` with end-to-end binary tests for `gently init --antigravity`, idempotency, `--resolve-raw-values`, shell-quoting execution of the installed command against an Antigravity `SessionStart` payload, symlink rejection on `~/.gemini` / `~/.gemini/config`, and `gently uninstall --antigravity`.
- [ ] **Step 3:** Extend `tests/hook.rs` to test `gently hook --harness antigravity` for:
  - Verified neutral JSON stdout on success, malformed JSON stdin, and missing fields (always exit 0).
  - Full event sequence (`SessionStart`, `PreInvocation(0)`, `PreToolUse`, `PostToolUse`, `PostInvocation(0)`, `Stop`) producing expected outbox spans and `hook:*` receipts carrying `gently.hook.tool_name` and `gently.hook.tool_use_id`.
  - Encrypted raw capture fallback to length-only telemetry when policy is unavailable/expired.
- [ ] **Step 4:** Extend `tests/raw_roundtrip.rs` to seal and decrypt an Antigravity `PreInvocation(0)` (`lastUserInput`), `PreToolUse` (`toolCall.args`), and failing `PostToolUse` (`error`) end-to-end.
- [ ] **Step 5:** Run full Rust suite & clippy:
  ```sh
  cargo test
  cargo clippy --all-targets -- -D warnings
  ```

---

### Task 7: Documentation Updates

**Files:**
- Modify: `README.md`
- Modify: `docs/reference/hooks.md`
- Modify: `docs/reference/compatibility.md`
- Modify: `docs/reference/cli.md`
- Modify: `docs/reference/otel-format.md`
- Modify: `docs/concepts/trace-model.md`
- Modify: `docs/guides/installation-and-recovery.md`
- Modify: `docs/guides/querying-and-mcp.md`
- Modify: `docs/getting-started/local-collector.md`

- [ ] **Step 1:** Add Antigravity column and notes to `docs/reference/hooks.md`.
- [ ] **Step 2:** Add checked Antigravity CLI (`1.5.27`) baseline and fidelity limits to `docs/reference/compatibility.md`.
- [ ] **Step 3:** Update CLI reference (`docs/reference/cli.md`), OTLP format (`docs/reference/otel-format.md`), trace model (`docs/concepts/trace-model.md`), quickstart/guides, and `README.md`.
- [ ] **Step 4:** Run docs build/tests if present (`cd docs && npm test` or `node test_build.mjs`).

---

### Task 8: End-to-End Live Verification

- [ ] **Step 1:** Run `gently init --antigravity` against the built binary and inspect `~/.gemini/config/hooks.json` and `~/.gemini/config/mcp_config.json`.
- [ ] **Step 2:** Start the local collector + export watcher (`--serve-queries`), run a real `agy` session (both default mode and `--sandbox` mode) that runs a succeeding tool, a failing tool, and queries its own traces through `gently` MCP (`list_traces` with `harness: "antigravity"`, `get_trace`, `trace_stats`).
- [ ] **Step 3:** Verify `gently traces --harness antigravity`, `gently trace <id> --waterfall` (passing integrity checks), `gently stats`, and `gently status` show clean capture with zero protojson errors in Antigravity logs and no permission-prompt regressions.
- [ ] **Step 4:** Test `gently uninstall --antigravity` cleanly removes only Gently's registrations while preserving unrelated hooks/MCP servers and `~/.gently` state.
- [ ] **Step 5:** Record exact checked versions and outcomes in `docs/reference/compatibility.md`.
