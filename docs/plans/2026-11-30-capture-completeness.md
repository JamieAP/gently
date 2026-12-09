# Capture completeness, harness compatibility and usage capture

**Goal:** Close the capture gaps measured by the 30 November 2026 audit, keep
up with Claude Code 2.1.332 and Codex 0.172.0, make a stalled export loud, and
record per-API-call token usage durably, without changing the identity of any
span a released version emitted or the collector schema.

**Evidence:** the audit compared Gently with surviving transcripts and rollouts
from 6 October to 30 November 2026 (span ids reproduced exactly from
`tool_use_id`). Every claim below was re-checked against this repository, the
Codex source at `rust-v0.172.0`, the installed Claude Code 2.1.332 bundle, and
payloads captured from a headless Claude Code session in a temporary project.
The field-level matrix is in [compatibility](../reference/compatibility.md).

## Spec

### Problems, as measured, and what the code shows

| # | Audit finding | Verified cause | Decision |
| --- | --- | --- | --- |
| 1 | Codex: 0 of 3,102 rollout tool failures flagged; 1,085 Codex tool spans never close. | Codex runs `PostToolUse` only when a handler succeeds (`core/src/tools/registry.rs`). A shell command's `PostToolUse.tool_response` is its output text with no exit code (`ExecCommandToolOutput::post_tool_use_response`); 3,059 of the 3,102 are non-zero exits inside code-mode `exec`, whose exit code exists only in the rollout. | Settle a call with no `PostToolUse` at turn end as an error (`no_result`). Do **not** parse output text for exit codes. A structured shell exit status needs an upstream field. |
| 2 | Claude: 483 tool spans never close; 233 of 1,382 transcript errors missed. | A refused call fires `PreToolUse`, `PermissionRequest` (no `tool_use_id`), then `PostToolBatch` listing the id, and never `PostToolUse`/`PostToolUseFailure`. `PermissionDenied` fires only for auto-mode classifier denials (49 of the 232), so the audit's proposed fix alone would miss ~80%. | `PostToolBatch` settles still-open listed ids as `not_executed`; `PermissionDenied` settles its id as `permission_denied`; `Stop`/`StopFailure`/`SubagentStop`/`SessionEnd` settle the rest as `no_result`. |
| 3 | Codex: 1,788 subagent tool spans lack `agent_id`; `turn_id` on 14% of tool spans. | Fixed already: `agent_id` since 22 October (0 of 12,616 later subagent-typed Codex tool spans lack it), `turn_id` since 29 October (100% of 7,240 later tool spans). The gaps are historical. Codex sends `agent_id` only for thread-spawned subagents. | No capture change. Backfill of historical Codex turn ids stays Part B of the turn-indexed plan. Measured by `scripts/capture-completeness.py`. |
| 4 | 4,432 zero-width phantom agent spans; agent counts inflated ~2.3x. | Claude builds `SubagentStop` for any agentic loop with an agent id, including internal loops that never fire `SubagentStart`; their `agent_type` is empty or the main agent's. Only 4 of 9,711 historical phantoms share an agent id with any other span. | A `SubagentStop` with no open record and no recorded activity in the child scope emits no agent span; its receipt remains. |
| 5a | Codex `wait` (639) and `write_stdin` (73) never hooked. | Deliberate upstream: both are transport for an existing exec; a poll that sees completion emits the original command's `PostToolUse` (0.172.0). | Nothing to fix; documented. |
| 5b | Codex compactions 201/245. | 0.172.0 fires `PreCompact` on all three compaction paths; the shortfall was not attributable from data (guardian and internal threads have no hooks). | Re-measure on current Codex; no change. |
| 5c | Claude prompts 2,633 vs 1,675 human prompts. | `UserPromptSubmit` fires for every prompt Claude accepts, including system-initiated ones (task notifications, scheduled re-entries); the hook carries no origin flag. | Definition: a Gently turn is one harness-accepted prompt plus inferred continuation turns. It is not a count of human prompts. Documented; no change. |
| 6 | Collector down 21 days unnoticed. | `gently status` has the data but no verdict; the hook is silent by contract; the MCP error does not say what to run. | `export_state` verdict, `gently status --check`, a SessionStart `systemMessage` when the backlog is stale, and an actionable query error. No new daemon. |
| 7 | No token usage, no per-API-call events, Claude spans rarely carry the model. | Claude hooks carry no usage or model outside `SessionStart`/model switches; the transcript (flushed before `Stop`) has one line per content block with the message's final `usage`. Codex 0.172.0 adds `PreModelRequest`/`PostModelRequest` hooks whose post event carries `token_usage` and `response_id`. | Capture usage as one `model_request` span per API response (below). |

### Decisions

- **Settlement is an explicit op, not a flag.** `SpanOp::SettleTools { pending,
  outcome }` with `Pending = Ids | Turn | Agent | Session` and
  `Settlement = PermissionDenied | NotExecuted | NoResult | Interrupted`. The
  parsers stay pure; `apply` selects open records. Rejected: closing at the
  next unrelated event (wrong turn), and a timeout sweep (needs a daemon).
- **Definite outcomes consume the open record; inferred ones do not.** A Codex
  command still running in a background terminal at `Stop` reports later; its
  real close then keeps the original start and parent, and the collector merge
  (equal quality, later end wins; a `duration_ms` report always wins) lets it
  supersede the inferred error.
- **Settled spans keep `gently.event` from their open** and add
  `gently.settled_by`, so the collector still counts them as tool executions
  (its `TOOL_EXECUTION` filter excludes spans whose event is `PermissionDenied`).
- **No exit-code inference from text** (unchanged policy). Rejected: parsing
  "Process exited with code N"; reading the rollout per call (compressed,
  inner code-mode ids absent).
- **Phantoms are dropped, not tagged.** The receipt already preserves the
  event; an agent span with no work misleads every count. Rejected: tagging
  with `gently.agent_unopened` (every consumer must learn to filter).
- **Usage as spans, not a new table.** A `model_request` span per API response
  rides the existing OTLP path, outbox, collector schema and MCP queries.
  Rejected: a separate usage store (new sync path, migration, MCP tools).

### Usage capture design

| | Claude Code | Codex ≥ 0.172.0 |
| --- | --- | --- |
| Source | Assistant lines in `transcript_path` (main) and `agent_transcript_path` (subagent), read incrementally at `Stop`, `StopFailure`, `SubagentStop` and `SessionEnd`. | `PostModelRequest` hook, registered `async = true` so it never delays sampling. |
| Identity | `SpanId::derive(line.sessionId, "api:" + message.id)` in the trace of the line's own `sessionId`. Lines of one message repeat the same usage, and a fork's copied lines keep their original `sessionId`, so every copy and re-read is the same span; a copied response of a session Gently never captured is still recorded, under that session's trace. | `SpanId::derive(root session, "api:" + response_id)`: one span per response within the root session. An attempt with no response keeps `SpanId::derive(scope, "api:" + request_id + ":" + attempt_number)`. No released version emitted Codex usage spans, so no stored id changes. |
| Attributes | `gently.model`, `gently.message.id`, `gently.request_id`, `gently.stop_reason` (enum), `gently.usage.input_tokens`, `.output_tokens`, `.cache_read_input_tokens`, `.cache_creation_input_tokens`, `.cache_creation_5m_input_tokens`, `.cache_creation_1h_input_tokens`, `.thinking_tokens`, `.web_search_requests`, `.web_fetch_requests`, `gently.service_tier`, `gently.usage.source = "transcript"`. | `gently.model`, `gently.response_id`, `gently.request_kind` (sampling or compaction), `gently.request_status`, `gently.attempt`, `gently.usage.input_tokens`, `.cached_input_tokens`, `.cache_write_input_tokens`, `.output_tokens`, `.reasoning_output_tokens`, `.total_tokens`, `gently.error.bytes`, `gently.usage.source = "hook"`. |
| Parent | Session root or subagent of the line's session; `gently.turn_id` of the turn that was running at the line's own timestamp (the latest turn of the session started at or before it, a line exactly on a boundary belonging to the later turn), from turn starts recorded locally when each turn is first seen. A line older than every known turn, and copied lines of another session, carry no turn. The read bounds therefore cannot move a response to another turn. | Current turn (`turn_id`), in the executing subagent's scope. |
| Time | The line's own timestamp. | Hook time. |

- **Cursor:** a local `transcript_cursors(path, file_id, offset)` table, where
  `file_id` is device, inode and first-line length. Only complete lines are
  consumed; a shrunk or different file restarts at 0; each hook reads at most
  16 MiB and 256 responses per transcript and continues on the next event, so
  an upgrade catches a long transcript up over several events. Usage spans are
  queued in their own rows (at most 32 spans each), never in the event's row,
  and the cursor advances in the same transaction. Idempotent ids make a
  restart safe.
- **Privacy:** the hook reads transcript lines in memory and keeps only the
  allowlisted numbers, enumerations and identifiers above. No content, path
  fragment or tool data leaves the parser; nothing is sealed. Off unless the
  owner opts in (decided after review): an absent `capture_usage` key reads
  nothing, so an upgrade alone keeps the earlier "does not read transcripts"
  behaviour; `gently init --claude` writes `capture_usage = true` and says
  so, keeping an explicit `false`; `GENTLY_CAPTURE_USAGE` overrides both
  ways. While off, `gently status`, `gently usage` and MCP `token_usage` say
  how to enable it. Codex usage stays on: Codex hands the counts to the
  `PostModelRequest` hook the owner registered and trusted, and no file is
  read, so the registration is the consent.
- **Volume:** one span per API response (about 44k Claude and 69k Codex
  responses over the audit window, ~12% more spans). No receipts for Codex
  `PostModelRequest` (point event).
- **Migration:** no schema migration; existing spans and ids are unchanged,
  and old collectors store the new spans as ordinary rows. The constraint is
  the collector's per-request limit of 32 spans and 1 MiB, which a single
  outbox row must meet because the exporter never splits a row: every hook
  now queues its spans in rows of at most 32 spans and 768 KiB, and usage
  spans never share a row with the event's own spans (a long turn or the
  first read of an existing transcript can yield hundreds of responses). Sessions captured before
  the upgrade get usage only for transcript lines still on disk when a later
  event in that session reads them; deleted transcripts stay unrecoverable.

### Out of scope

Other harnesses (no hooks); live capture of Codex guardian threads (no hooks;
[S10](#s10-usage-backfill) records their past usage from rollouts); Claude
side calls (titles, classifiers, web summarisers) that never reach a
transcript; Codex rollouts without `token_usage_record` lines, which cannot
be backfilled (every rollout examined has them); collector-side token rollups
and MCP cost tools (the attributes are queryable through `search_spans` now);
calls Claude rejects before `PreToolUse` (128 in the audit; they appear only in
`PostToolBatch` without an open record).

### S8 token usage rollups

The question the audit could only answer from raw transcripts: where did the
tokens go, by harness, model, session, turn, agent and project, over time.

**Where the rollup lives.** One narrow row per `model_request` span in a new
collector table, `usage_calls`, maintained by `AFTER INSERT/UPDATE/DELETE`
triggers on `spans` (migration `0004_usage_calls.sql`). The rows hold the
group columns (harness, model, session, trace, turn, agent id and type, cwd,
time) and seven token counts. Rejected:
- *Query-time aggregation over `spans`* through `idx_spans_name_start`: no full
  scan, but every query parses JSON attributes of every usage span and reads
  fat rows out of an 11 GB table; it grows with history.
- *Lifting usage into new `spans` columns*: same fat-row reads, and ten mostly
  NULL columns on every span.
- *Pre-aggregated daily rollups*: lose session and turn, and re-reports would
  need subtract-then-add bookkeeping.
- *Maintaining the table from Worker code at ingest*: an older Worker writing
  to a migrated database would silently skip rows, and deletes would need
  their own path. Triggers make the projection a database invariant, equal to
  the stored spans whichever Worker wrote them and however envelopes were
  split, ordered or re-delivered.

**Normalisation in one place.** The `usage_projection` view: Codex input
includes cached and cache-write input (verified in `codex_protocol::TokenUsage`
at `rust-v0.172.0` and main: `non_cached_input = input − cached`, and the
`cache_write_tokens` parse test has `cached + cache_write = input`), so
uncached input is `input − cached − cache_write`; Claude input is already
uncached. Output includes reasoning/thinking in both. `gently.usage.source`
selects the convention, not the harness label and not which cache keys happen
to be present: `hook` (Codex's own report) is inclusive, `transcript` (Claude)
is not, a missing cached or cache-write count is 0, and a span with no source
falls back to the presence of `gently.usage.cached_input_tokens`.

**Counting API responses, not spans.** The capture side's span ids may change
(the review found a forked transcript re-derives the same message under a new
span id). Rollups therefore read `usage_counted`, one row per
`(tenant, call_key)` where `call_key` is the message id, else response id,
else request id and attempt; the lowest span id wins. Correct under the current
and any future id scheme; with response-scoped ids it is a no-op. Cost: an
index seek per row (`idx_usage_calls_call_key`), about doubling an unfiltered
rollup.

**Query surface.** A new `op=usage` rather than a mode of `op=stats`: a
parameter that changes the response type is a flag, and an older collector
would ignore it and return tool stats that a new client would misread; a new
op is a 404 on an older collector, which the client names. Up to four
dimensions, exact filters, ten orders, `limit` with a `truncated` flag
(fetched as `limit + 1`), totals over every matching call, and `recorded`
(whether the tenant has any usage), so a store where capture never ran says so
rather than reporting zeros. `op=traces` and `op=turns` gain a `usage`
summary, evaluated per returned row after the limit: additive, `null` when
none.

**Agents.** Claude transcript usage now carries `gently.agent_id` and
`gently.agent_type` on the span, as Codex already does, so per-agent rollups
never join to a parent span that may arrive later. The type comes from the
`SubagentStop` payload and is kept with that transcript's cursor, so lines read
after the agent closed keep it.

**Prices.** The collector stores no prices. The CLI and MCP take an optional
owner-supplied table (`--prices`, or `usage-prices.json` in the state
directory; MCP callers cannot supply prices) and add an `estimated_usd`
labelled `configured`, the harness vocabulary for user-supplied prices
(Claude Code's `pricing` enum on model-switch spans, whose
`gently.estimated_cache_write_usd` stays a pass-through harness estimate).
Rationale for offering it at all: 97% of tokens are cache reads at roughly a
tenth of the input price, so token counts alone point at the wrong sessions.
Rationale for no built-in catalogue: prices change, and a stale default is
confidently wrong. The client asks for the grouping split by model, prices each
row, folds it back, and refuses a truncated result rather than misstate a
group. A group (or the total) that includes an unpriced model has a null
`estimated_usd` and its `unpriced_calls` and `unpriced_tokens`, never a partial
sum, and `--order cost` sorts those last. Flat rates cannot express long-context surcharges; `calls_over_200k`
shows that exposure.

**Compatibility.** Additive everywhere: a new table, views, triggers, op and
response field; no existing response changes type. An old CLI ignores `usage`
fields; a new CLI names an old collector (404) or old watcher (`query
operation is not read-only`) as the thing to restart. Collector and watcher
come from the same release and restart together.

**Measured cost** (SQLite 3.54 on the development laptop, synthetic data):
- Migration on the live collector, read-only: the backfill's read is a seek on
  `idx_spans_name_start` per tenant; on the live 11 GB, ~837k-span database
  (0 usage spans today) it took 49 ms. Creating the empty table, views and
  triggers is constant time.
- Backfill: ~52 µs per existing usage span (50k in 2.6 s), single statement,
  idempotent; resumable by re-running.
- Ingest: ~59 µs extra per usage span (50k with triggers 3.46 s vs 0.53 s
  without); other spans unaffected (50k in 0.29 s).
- Storage: `usage_calls` plus indexes ~350 bytes per call (384 MB at 1.1M
  calls, about 18 months at the audit's rate).
- Queries at 1.1M calls: by model or by session over all time ~1.07 s
  (0.47 s without the once-per-response check), totals 0.72 s; a 7-day
  window 17 ms; one session < 1 ms.

### S10 usage backfill

Live capture records only what happens after install. The harnesses already
hold the history (Claude transcripts for 30 days by default, Codex rollouts
indefinitely), so `gently usage backfill` records it as the same
`model_request` spans, and a response seen both ways must count once with the
live attribution, whichever arrives first.

**Decisions.**
- *Identity.* Claude reuses live capture's parser and crediting, so a backfilled
  response is the span live capture would emit. Codex rollout records carry
  `response_id`, `thread_id`, `session_id` and `turn_id` but no request id or
  attempt (verified on real rollouts: every record has all four, and
  response ids are unique). The live Codex span is therefore keyed by
  `response_id` within the root session, so a backfilled response is the same
  span as the live one. This changed an unreleased id; no released version
  emitted Codex usage spans.
- *Ranks in the collector.* A usage report ranks live (2), backfilled original
  (1), copy (0). A higher rank always replaces a lower one, a lower one never
  replaces a higher one, equal ranks below live keep the first report (so a
  re-run changes nothing), and when rank decides, the kept report's times
  stand. Live capture keeps the turn span, pane and its own timing; a
  backfill only fills gaps.
- *`gently.usage.copied` on every backfilled report.* A collector from before
  ranks records a copy only when nothing is stored, so it can never let a
  backfill displace live capture. Upgrade the collector with the CLI; with an
  older collector a live Codex report that arrives after a backfill of the same
  response may not replace it. The response still counts once, and the
  attribution is the rollout's, with the same session, turn, agent and model.
- *Counting per call key.* The dry run and the per-session counts count
  responses as the collector does (one per call key, credited to the lowest
  span id), so a dry run predicts `gently usage`.
- *Cursors.* Claude responses before a transcript's live cursor are counted as
  already recorded. A main transcript read cleanly to its end moves its cursor
  forward (never back), so live capture does not read it again. A subagent
  transcript's cursor moves only if live capture already keeps one. Queued span
  ids are remembered in `usage_backfill` (additive local table), so an
  interrupted run resumes and a re-run queues nothing.

**Rejected.**
- *Rely on the collector's `usage_counted` dedupe alone.* A response would be
  two spans, the counted one chosen by lowest span id, which is arbitrary
  attribution, and every trace would show duplicate spans.
- *Derive Codex usage from `token_count`.* It repeats, and forked threads start
  at the parent's running total, so it overcounts.
- *A backfill-only marker without `copied`.* An older collector would let a
  backfill displace live capture.
- *A new `gently.usage.source = rollout`.* It needs a migration, and an older
  collector would treat the input as uncached and overcount by the cached
  share. Codex backfilled spans carry `gently.event = RolloutUsage` and no
  `source`, so the collector's key-presence rule reads them as Codex-inclusive.
- *Turn spans for historical Codex turns.* Their times would be the
  backfill's. The `gently.turn_id` attribute is enough for rollups.

## Plan

Each slice is independently shippable and re-measured with
`python3 scripts/capture-completeness.py <collector D1 sqlite> --since <upgrade date>`.
Usage capture (S6, S7) is re-measured against the harnesses' own records with
`python3 scripts/usage-completeness.py --query --since <re-init time>` (or a
collector D1 path instead of `--query`), which exits non-zero unless the
thresholds below hold for every harness with data: missing, extra (Codex
compaction requests excepted) and count-mismatched responses all 0; turn ID on
100% of matched Codex responses and ≥ 99% of Claude ones; Claude subagent
responses 100% attributed to their agent and no main-thread response carrying
one. `scripts/test_usage_completeness.py` covers it end to end.

- [x] **S1 Settle unreported tool calls** (`v1/capture-completeness`).
  Accept: Claude open tool share for spans captured after upgrade < 0.1%
  (audit: 0.5%); Claude transcript errors with error status ≥ 99% (audit
  83.1%); Codex tool spans that end open only for calls still running at
  session end; three end-to-end tests fail on `main` and pass.
- [x] **S2 Drop phantom agent spans** (`v1/capture-completeness`). Accept: new
  zero-width `SubagentStop` agent spans = 0; agent spans per real subagent ≈ 1
  (audit 2.3).
- [x] **S3 Claude 2.1.332 / Codex 0.172.0 compatibility**
  (`v1/capture-completeness`). Accept: init registers every observational
  Claude event (32) and the compatibility matrix is current.
- [x] **S4 Re-measurement script** (`scripts/capture-completeness.py`).
- [x] **S5 Export staleness** (`v1/export-staleness`, separate PR). Accept: with a backlog
  older than an hour and no recent success, `gently status --check` exits 3
  and SessionStart shows one warning.
- [x] **S6 Codex usage from `PostModelRequest`** (`v1/usage-capture`).
  Accept: `model_request` spans equal Codex API responses for sessions after
  re-init (compare `token_usage_record` lines per rollout). Verified live on
  1 December 2026: one `codex exec` (0.172.0) session in a temporary
  directory, with the hooks supplied only for that run as `-c` session flags
  (trusted through session-flag `hooks.state` hashes, the owner's own handlers
  disabled for it, nothing written to `~/.codex`), drove the built hook into a
  temporary store, local collector and D1. Its rollout's 2
  `token_usage_record` responses equal the 2 `model_request` spans exactly
  (input 40,123, cached 33,792, cache write 0, output 40, reasoning 0; uncached
  input 6,331 in `gently usage` and MCP `token_usage`), both with the turn id,
  main-thread attribution, `async` kept (no "running async … synchronously"
  warning) and 8–9 ms per hook. `scripts/usage-completeness.py`: PASS.
- [x] **S7 Claude usage from transcripts** (`v1/usage-capture`). Accept: per
  session, summed `gently.usage.*` equal the transcript's per-`message.id`
  usage exactly, including subagents. Verified exactly (messages and all four
  token totals) on a real Claude Code 2.1.332 headless transcript through the
  built hook; subagent catch-up covered by end-to-end tests. Re-verified live
  on the final code on 1 December 2026 with Claude Code 2.1.333 (`claude -p`
  with `--settings` hooks, `--setting-sources project`,
  `GENTLY_CAPTURE_USAGE=1`): 5 responses (4 main, 1 general-purpose subagent)
  equal the transcripts' per-`message.id` usage in every field (input 12,
  output 370, cache read 71,889, cache write 19,590 = 10,411 5m + 9,179 1h,
  thinking 143), each on the turn running at its timestamp (4 in the first
  turn, 1 in a system-initiated second), the subagent's with its agent id and
  type. `scripts/usage-completeness.py`: PASS.
- [x] **S8 Collector token rollups and MCP cost view** (`v1/usage-rollups`,
  stacked on `v1/usage-capture`). Design and decisions are in
  [S8 design](#s8-token-usage-rollups) below. Accept, each backed by a test:
  - per-model, per-session, per-turn, per-agent, per-cwd, per-day/week groups
    keep uncached input, cache read, cache write (5m/1h), output and reasoning
    apart, with prompt-size buckets and totals (`worker/test/usage.test.ts`
    "groups by …", `scripts/test_usage_rollups.py`);
  - Codex inclusive input normalises to uncached input (both tests above);
  - a re-reported span, a retried hook and a re-exported transcript each
    count once; the same response recorded under two span ids (forked
    session) counts once; any split into envelopes, order or re-delivery
    gives identical rollups (`usage.test.ts` "counts a re-reported call
    once", "counts one API response once …", "is the same however …");
  - `usage_calls` always equals the projection of stored spans, through
    deletes and renames, and the 0004 backfill is idempotent and moves no
    trace generation ("stays equal …", "backfills …");
  - queries read `usage_calls` through an index and never `spans`; the
    projection is a key lookup; the backfill is a seek on
    `idx_spans_name_start` (`usage.test.ts` "usage query cost");
  - a store with no usage says so (`recorded: false`, a `note`, a CLI
    sentence) instead of zeros ("says whether any usage was ever recorded",
    `usage_report` unit tests, the e2e test's first assertions);
  - calls without a turn group under a null turn ("buckets calls without a
    turn id …");
  - prices: weighting is client-side, folds by-model rows back exactly,
    refuses truncated input, and orders by cost only with a table
    (`usage_report` unit tests, e2e `--prices`);
  - compatibility: an old collector (404) or old watcher (unrelayed op) is
    named as the thing to upgrade; old collectors' traces/turns without
    `usage` still read; new fields are additive (`tests/trace_pages.rs`
    usage tests, `query_broker` tests, `worker.test.ts` turn shapes);
  - MCP `token_usage` is listed with its schema, kept in
    `response_fields`, and its default response is under 8 KB
    (`tests/mcp.rs`, `cmd_mcp` schema tests, e2e).
  Live re-measurement after install: `gently usage --by harness --last 7d`
  against the transcript-derived totals of the 30 November audit method.
- [ ] **S9 Upstream asks.** Codex: exit code in shell `PostToolUse`, and
  `agent_id`/`thread_id` on tool hooks of non-thread-spawn subagents. Claude:
  `tool_use_id` on `PermissionRequest`, and a result hook for refused calls.
  Drafted, not filed: [upstream asks](2026-11-30-upstream-asks.md). None is
  satisfied by Codex 0.172.0 (latest stable) or main, or Claude Code 2.1.333.
- [x] **S10 Backfill usage already on disk** (`v1/capture-usage`). Design and
  decisions are in [S10 design](#s10-usage-backfill). Accept; the tests are
  `scripts/test_usage_backfill.py` (end to end against a real local Worker and
  D1), `worker/test/attribution.test.ts` "backfilled usage reports" and Rust
  unit tests in `cmd_backfill.rs`, `rollout_usage.rs` and gently-store
  `transcripts.rs`:
  - identity: a response recorded live and backfilled, in either order and for
    both harnesses, is one span and counts once with the live attribution; a
    re-run queues nothing (exit 3); a forked Claude transcript and a forked
    Codex thread (whose `token_count` totals start at the parent's) count each
    response once; more than 32 responses in one file queue in rows of at most
    32 spans;
  - attribution: Claude main, subagent and workflow-agent transcripts give the
    agent id and type, a copy in another session is marked `copied`, and a
    turn id appears only from turns Gently recorded; Codex main, spawned
    (agent id = thread id, role or `default`) and guardian (`guardian`)
    threads, the turn's model, effort and cwd, Codex's own turn id, and
    `request_kind = compaction` for compaction responses; zstd rollouts read;
  - privacy: only counts, models, ids, enumerations and the cwd leave the
    parsers; an excluded directory is never opened (its file is made
    unreadable in the test); `--exclude-cwd` drops Claude responses by line cwd
    and Codex rollouts by thread and turn cwd; `capture_usage` is neither read
    nor changed; nothing is written under the harness directories;
  - operations: an interrupted run resumes; spans queue in transactions of at
    most 256 with a 20 ms pause, and concurrent hooks keep their usual
    latency while a backfill runs (measured; figures below are from
    synthetic volumes only);
  - real-data comparison: a dry run and a real run into a temporary store and
    collector, against an independent extract of the same transcripts and
    rollouts, matched every response and token type; differences were
    confined to responses still streaming at the extract's snapshot, rows
    the extract synthesised from `token_count` events (not responses), and a
    thinking count the extract had not stored;
  - completeness: `python3 scripts/usage-completeness.py --backfill` on the
    resulting collector: PASS for both harnesses (0 missing, 0 extra, 0
    mismatched; Codex turn id 100%; Claude subagent attribution 100%).
  Owner steps after install: `gently usage backfill --dry-run`, then
  `gently usage backfill`, wait for `gently status` to show the backlog
  drained, then run the completeness check above. Add `--exclude-cwd CLIENT`
  to each to leave a project out.
