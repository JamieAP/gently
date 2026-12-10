# Changelog

Notable changes are recorded here using [Keep a Changelog](https://keepachangelog.com/).
Gently follows [Semantic Versioning](https://semver.org/) from 1.0.0; pending
changes appear under Unreleased.

## [Unreleased]

## [1.1.0] - 2026-12-10

Cross-harness observational tracing (adding Google Antigravity alongside Claude Code and Codex), token usage rollups and historical backfill, turn-indexed queries, session exploration MCP tools, direct D1 public metadata search, local MTPLX `0.6B` semantic search with age-sealed `GSV2` shards, and three rounds of security/correctness hardening. See [release verification](docs/releases/1.1.0/verification.md) for the evidence.

### Added

- Add direct D1 public metadata search (`gently search --metadata`, MCP `search_spans(query=...)`, and Worker `op=search_metadata`), enriched trace summaries (`device_id`, `cwd`, `models`, `duration_ms`, `tool_count`, `subagent_count`), and `tool_category`, wildcard, comma-list, `has_errors`, `min_turns`, and `offset` query filters.
- Add MCP session exploration tools (`sessions`, `session_overview`, `list_errors`, `files_touched`, `get_span_context`, `compare_turns`, `search_content`) and self-documenting workflow recommendations in MCP `initialize` instructions.
- Add local MTPLX `0.6B` semantic search over decrypted turns, errors, and age-sealed `GSV2` `fp16` vector shards (`gently search --semantic`, MCP `search_content(mode="semantic")` single/batch `1–20` `queries`, and `gently semantic index|status|compact|clear|eval`), served over an owner-only Unix socket worker (`scripts/semantic-local` / `scripts/gently-semantic-worker.py`) and persisted in `gently-store` v5 shard and watermark tables with zero plaintext or unencrypted embeddings on disk and zero cross-call decryption key caching.
- Add `scripts/collector-local --replace` (`flock`-backed restart and `SIGHUP` handling) plus D1 migrations `0005_turn_id_gen_and_usage_left_join.sql` and `0006_start_key_indexes.sql`, and `idx_spans_*_start_key` expression indexes in `worker/schema.sql` for sign-aware timestamp sorting.
- Add Google Antigravity support across Antigravity CLI (`agy`), Antigravity
  2.0 and Antigravity IDE (`gently.harness = "antigravity"`): new
  `gently_harness::Antigravity` adapter for `SessionStart`, `PreInvocation`,
  `PostInvocation`, `PreToolUse`, `PostToolUse` and `Stop` (with subagent
  scoping via `rootConversationId`, allowlisted `terminationReason` status
  mapping, and encrypted raw capture for `lastUserInput`, `toolCall.args`,
  `result` and `error`), `gently init --antigravity` / `gently uninstall
  --antigravity` managing `~/.gemini/config/hooks.json` and
  `~/.gemini/config/mcp_config.json`, `--harness antigravity` on `hook`,
  `capture`, `traces`, `spans` and MCP tools, synthetic `gently.turn_id`
  stamping for counter-keyed turns, collector metadata guards for
  `lastUserInput`/`result`, and `.gemini`/Antigravity payload coverage in the
  public-repo sanity gate.
- Add `gently usage backfill`, which records the token usage the harnesses
  already wrote to disk: Claude Code transcripts (including subagent and
  workflow-agent transcripts) and Codex rollouts, plain or zstd. It produces the
  same `model_request` spans live capture does, so a response captured both ways
  counts once with the live attribution, in either order. Running it is the
  consent to read those files; it does not read or change `capture_usage`, and
  it is read-only on the harness directories. Flags: `--harness`,
  `--exclude-cwd` (repeatable; matching directories and files are skipped
  before they are opened), `--since`, `--until`, `--dry-run`, `--json`,
  `--claude-dir`, `--codex-home`. Exits 0 when done, 2 when some files were
  unreadable (run again) and 3 when there was nothing to record. An interrupted
  run resumes and a re-run queues nothing, through a new additive local table
  `usage_backfill`. Codex compaction responses get `gently.request_kind =
  compaction`. See the [CLI reference](docs/reference/cli.md#gently-usage-backfill).
- Record token usage for every Claude Code API response. At `Stop`,
  `StopFailure`, `SubagentStop` and `SessionEnd` the hook reads the new lines of
  the transcript Claude names (main and subagent) from a stored offset, at
  most 16 MiB and 256 responses per transcript per event, and emits one
  `model_request` span per response at the message's own time with
  `gently.usage.*` counts, the model, request id and stop reason. A response is
  credited to the session its line names and has one span id however many
  transcripts copy it (forks). Usage spans are queued in rows of their own, so
  a long turn cannot cost the event its delivery. Claude deletes transcripts
  after 30 days by default, so this keeps a durable cost record. Nothing but
  those counts and ids is kept. A new local `transcript_cursors` table is
  additive; older releases ignore it.
- Record token usage for every Codex model response (Codex 0.172.0 or later).
  `gently init --codex` registers `PostModelRequest` as an asynchronous
  observer, so it never delays sampling; each response attempt becomes one
  `model_request` span in its turn with `gently.usage.input_tokens`,
  `cached_input_tokens`, `cache_write_input_tokens`, `output_tokens`,
  `reasoning_output_tokens` and `total_tokens`, the model, response id, request
  kind and status. Only counts and identifiers are kept; error text is measured.
  Rerun `gently init --codex` and trust the new handler in `/hooks`.
- Register Claude Code's `PreSkillShellCommand` hook (2.1.332) as a turn
  marker with tool metadata, and keep the newer `mcp_server` field, the counts
  of `background_tasks` and `session_crons` on `Stop`/`SubagentStop`, and the
  byte length of `session_title`. Rerun `gently init --claude` to register it.
  The compatibility reference records a 30 November 2026 check of Claude Code
  2.1.332 and Codex 0.172.0.
- Answer "where did the tokens go" without SQL. The collector keeps one
  narrow row per API response (`usage_calls`, maintained by triggers on
  `spans`) and `op=usage` rolls it up by harness, model, session, turn, agent
  type, agent, working directory, day or week, with uncached input, cache read,
  cache write (5m/1h), output and reasoning apart, prompt-size buckets and
  totals. Codex's inclusive input is normalised to uncached input. A response
  recorded in two sessions counts once. `gently usage` and the MCP
  `token_usage` tool present it; `traces`, `turns` and their MCP tools gain a
  per-trace and per-turn `usage` summary. Prices stay out of the collector: an
  optional local `usage-prices.json` (or `--prices`) adds a `configured`
  `estimated_usd`, which is null for a group or total that includes an
  unpriced model (with `unpriced_calls` and `unpriced_tokens`) rather than a
  partial figure. Migration `0004_usage_calls.sql` backfills through the name
  index, reading usage spans only; restart the collector and the query watcher
  from this release to use it.
- Add `scripts/capture-completeness.py`, a read-only audit of a collector
  database that reports open tool spans, tool error shares, settled and phantom
  agent spans, Codex agent and turn attribution gaps and a per-week trend for
  each harness. See [Troubleshooting](docs/guides/troubleshooting.md#measure-capture-completeness).
- Add `scripts/usage-completeness.py`, a read-only post-install check that
  compares recorded `model_request` spans with the harnesses' own records
  since a given time: Codex rollouts' `token_usage_record` lines and Claude
  Code transcripts' per-`message.id` usage. It reports responses matched,
  missing and extra, token deltas by type, turn and subagent attribution per
  session and in total, and exits non-zero on FAIL. See
  [Troubleshooting](docs/guides/troubleshooting.md#verify-token-usage-capture).
- Add `gently raw identity --plain` and `GENTLY_READER_IDENTITY` launcher
  support so a vault-held software reader can be handed over a private pipe to
  `gently export --serve-queries --identity-fd` without writing key material to
  disk or exposing it in child environments. Broker `raw_resolve` requests now
  audit the calling peer's PID and outcome to `export.log`.
- Make a stalled export loud. `gently status` leads with an `export_state` row
  (`idle`, `flowing` or `STALLED: ...`) and `--json` gains `export.state` and
  `export.oldest_pending_unix_nano`. `gently status --check` prints nothing and
  exits 0 when export is idle or flowing, and exits 3 with the summary on stderr
  when it is stalled, for a scheduler you already run.
- Warn on `SessionStart` when export has been stalled longer than
  `stale_export_warning_hours` (default 6, `0` disables): the hook prints one
  `systemMessage` JSON line shown to the user, the only case where the hook
  writes to stdout.
- Tell the user what to run when no local query watcher answers a query.
- Make the turn (one user prompt and everything it caused) a first-class query
  unit so multi-day sessions can be read turn by turn. Capture stamps
  `gently.turn_id` on every span in a turn and `gently.turn_ordinal` on turn
  spans; the collector lifts it to an indexed `spans.turn_id` column (migration
  `0002_turn_id.sql`, which also backfills existing rows from their attributes
  and parent links — see [Worker rollout order](docs/reference/worker.md#rollout-order)
  for chunking on large remote D1 databases — and `0003_turn_id_hook_prompt.sql`,
  which re-tags receipts that carry both hook keys from the prompt id), adds `op=turns`, a `turn_id` filter on `spans`, `stats`
  and paged `trace` reads, and `turn_count` on trace summaries. New CLI:
  `gently turns <trace>`, `gently trace --turn <ordinal|id>`,
  `--cursor`/`--page-limit`, `--raw`, `spans --turn-id`, `stats --trace-id
  --turn-id`, and help text on every query flag. New MCP tools: `list_turns`,
  `get_turn`, `get_trace_page`; `search_spans` and `span_attr_keys` accept
  `turn_id`. Historical Codex turn spans carry no turn attribute and stay
  untagged until a later backfill.
- Retain raw events larger than one object: up to 8 MiB serialized is split
  into independently encrypted 128 KiB chunks behind an encrypted manifest,
  stored as a dependency group whose manifest uploads only after every chunk is
  accepted, and reassembled completely or not at all by readers.
- Add `gently raw open --identity PATH`: open a retained export's raw values
  with an explicit reader, reading one JSON request on stdin and writing
  plaintext fields to stdout.
- Add `gently raw enrollment serve|request`: a run-scoped, owner-authorized
  enrollment service over an owner-only Unix socket that issues disposable
  workspace readers (or resumes a retained one at the next epoch) and hands them
  over only on a pipe.
- Add `gently export --identity-fd N` so a supervisor can hand the serving
  watcher an encrypted reader identity on a private descriptor; the watcher then
  resolves raw values for tokenless, identity-less socket clients. `gently
  config --check` accepts `resolve_raw_values` with `GENTLY_QUERY_SOCKET` in
  place of `raw_identity`.
- The local launchers pass `GENTLY_BROKER_IDENTITY` to the serving exporter as
  `--identity-fd`, so an opted-in MCP or CLI client without a `raw_identity`
  can resolve raw values through the private query socket.
- Add `GENTLY_COLLECTOR_STATE_DIR` to the local collector launcher for a
  private, owner-only D1 state directory outside the checkout.
- Report `raw_delivered` and `raw_delivered_bytes` in `gently status`.
- Add an optional macOS login service with explicit in-memory unlock, separately
  supervised export and read-only broker processes, and an opt-in login reminder
  opening a user-configured unlock command and terminal. Login starts locked; captures
  queue locally until unlocked. No credentials are saved in login files.
- Add a separate scheduled D1-to-private-R2 SQL backup Workflow template with
  verified upload completion markers. It requires operator provisioning and
  restore validation; it does not prune D1 or provide online archived queries.
- Create new state databases with incremental auto-vacuum, and add
  `gently state compact` to reclaim free pages and convert an existing database
  with a full `VACUUM`. It is explicit, never implicit, and deletes no rows.
  `gently status` now reports database size, free space and auto-vacuum mode, and
  states that raw retention is keep-forever. Gently never deletes captured traces
  or raw values.

### Changed

- Unify harness projection across Claude Code, Codex, and Antigravity, merging
  `turn:*` open/close prompt and trigger attributes across updates and hydrating
  full Antigravity responses from session transcripts in RAM during queries.
- Automatically migrate local encrypted `state.db` files in place from schema
  v2 through schema v5 (preserving shards and scoping watermarks per scope).
- **Gently can now read Claude Code transcripts, with your consent.** Earlier
  releases recorded transcript paths and never read transcripts, and that
  stays the default: with no `capture_usage` key, nothing is read, so
  upgrading the binary alone changes nothing. `gently init --claude` (new
  installs, and re-running it on an existing one) writes `capture_usage =
  true` and says so; an explicit `capture_usage = false` is kept. With it on,
  at turn, subagent and session ends the hook reads new transcript lines in
  memory and keeps only token counts, the model, the stop reason and
  message/request ids (details under Added). `GENTLY_CAPTURE_USAGE=1` or `0`
  overrides the file for one process. While it is off, `gently status`,
  `gently usage` and the MCP `token_usage` tool say how to turn it on. Codex
  usage needs no key: Codex delivers it to the `PostModelRequest` hook that
  `gently init --codex` registers and you trust in Codex, and no file is read.
- A Codex `PostModelRequest` usage span is now identified by its `response_id`
  within the root session, not by request id and attempt within the executing
  scope; an attempt with no response keeps request id and attempt. No released
  version emitted Codex usage spans, and the new identity is what lets a
  backfilled response be the same span as the live one.
- The collector ranks usage reports for one response: live, then a backfilled
  original, then a copy. A higher rank always replaces a lower one and a lower
  one never replaces a higher one; equal ranks below live keep the first report,
  so re-running a backfill changes nothing. Every backfilled report also carries
  `gently.usage.copied`, so a collector from before this release records it only
  when nothing is stored. Upgrade the collector together with the CLI.
- Raw-value resolution is now requested per call. The `resolve_raw_values`
  setting (and `gently init --resolve-raw-values`) is the permission; a read
  returns decrypted values only when it also asks with `--raw` or `raw: 1`.
  `get_trace`, `search_spans`, `whoami` and `span_attr_keys` therefore return
  metadata by default, whole-trace reads use the 32 MiB metadata budget unless
  raw values are requested, and asking for raw values without the permission
  fails explicitly instead of silently downgrading.
- Store each span resource once per tenant and capture device, referenced from
  its spans, instead of repeating it on every span, where it was the largest
  share of D1 storage. Responses are unchanged. Apply `worker/migrations` after
  `schema.sql` and deploy the Worker straight after; see the
  [Worker reference](docs/reference/worker.md#d1-schema-workerschemasql).
- Stop writing redundant data. `PostToolBatch` no longer seals a raw payload
  (its calls are already sealed by each tool's own hook) and records lengths and
  `gently.tool_calls.ids` only, counted as `metadata_only` capture. Instant
  marker events (for example `MessageDisplay`, `CwdChanged`, `Notification`,
  `PermissionRequest`, compaction) no longer add a duplicate `hook:<Event>`
  receipt; the marker span carries `gently.hook_payload.bytes` and its raw ref
  instead. Tool, turn, session and agent events keep their receipts.
- `scripts/collector-local` sets `X_LOCAL_OBSERVABILITY=false`, which stops
  Wrangler recording every request and D1 call into a local trace store that
  grew to hundreds of MB. The `[observability]` setting in
  `worker/wrangler.local.toml` does not control that store. Production config is
  unchanged.

### Security

- Update `p521` to `0.14.1` (`RUSTSEC-2026-0662` and yanked `0.14.0`).
- Complete three adversarial security and correctness hardening passes across
  `gently-raw`, `gently-store`, `gently-cli`, `gently-harness`, the Cloudflare
  Worker, and launcher/worker/sanity scripts: pragma-based backup schema DDL
  validation, zeroizing bounded readers/writers and exact `se_plugin` request
  preallocation, permanent enrollment epoch caps without 24h reset,
  subprocess-isolated `jq` worker with raised input and nesting bounds,
  case-insensitive metadata/raw attribute guards, `O_NOFOLLOW`/`O_NOCTTY`/peer
  credential enforcement, and broadened secret/identity/macOS home-path checks
  in `scripts/public-repo-sanity.py`.
- Support a separately scoped read credential, reject non-loopback plaintext
  HTTP, and add opt-in mandatory credential expiry and fail-closed Cloudflare
  rate-limit bindings. Local legacy credential setups remain supported.
- Update rustls to 0.23.46 (RUSTSEC-2026-0346 to 0349, including an
  unauthenticated ServerHello downgrade to classical key exchange and TLS
  secrets in `Debug` output) and quinn-proto to 0.11.19 (RUSTSEC-2026-0338 to
  0342). quinn-proto now uses rand 0.10.

### Fixed

- Record the executing subagent's id as `gently.agent_id` on Codex spans, matching
  Claude Code, so queries can filter by subagent. Checked against Codex 0.160.0
  and 0.163.0, which send the child thread id as `agent_id` (with `agent_type`)
  on tool and turn hooks inside thread-spawned subagents; those hooks nest under
  the subagent's `agent:<id>` span. Spans captured by earlier builds stay
  attached to the root turn.
- A copied response in a subagent transcript no longer carries the reading
  subagent's `agent_type`; only the agent that made the response is credited.
- `scripts/usage-completeness.py` now excludes by line for Claude (a line whose
  cwd matches `--exclude-cwd` is dropped, not its whole file), attributes agents
  correctly when several transcripts hold one response, and its listed-not-failed
  exception for extra Codex compaction requests now covers a backfill's
  `compaction` kind as well as the hook's `foreground_` and `background_`
  kinds. It gains `--backfill` for a window that holds backfilled usage.
- Close tool invocations that never get a result hook instead of leaving them
  open with unset status. A Claude call refused by a permission prompt, deny
  rule, blocking hook or the auto-mode classifier now closes with error status
  and `gently.error_type` `not_executed` (from its `PostToolBatch`) or
  `permission_denied` (from `PermissionDenied`). A call still open when its
  turn, subagent or session ends closes as `no_result`; Codex runs
  `PostToolUse` only for a successful handler, so this is how its failed,
  blocked and aborted calls become errors. A Codex `Interrupt` closes them
  unset with `gently.interrupted`. Inferred `no_result` closes yield to a
  result that arrives later. Every settled span names its event in
  `gently.settled_by` and keeps its span ID. Already stored spans are unchanged.
- Stop recording a zero-width `agent:<id>` span for a Claude `SubagentStop`
  that had no `SubagentStart` and no activity in that agent's scope. Claude
  sends these for internal loops; they inflated subagent counts about 2.3x. The
  event is still kept as its `hook:SubagentStop` receipt. Stored phantom spans
  are unchanged and can be recognised as zero-width `agent:` spans whose
  `gently.event` is `SubagentStop`.
- Secure Enclave readers ask for hardware authorization once per query rather
  than once per raw object. Gently unwraps a request's file keys in one
  `age-plugin-se` session and authenticates payloads natively; the `age`/`rage`
  CLI is no longer needed for reading. Row context is checked before any prompt.
  A reader file holding both kinds of identity now keeps its software
  identities and opens what they can without a prompt; previously a hardware
  line caused them to be ignored.
- The Worker reports a D1 plan limit as a storage outage instead of HTTP 500:
  503 with `Retry-After` until 00:00 UTC for the Free plan's daily row limits,
  and 507 when the database is full. Unexpected errors still return a generic
  500 and are now written to the Worker console for `wrangler tail`.
- MCP `jq` filters can use the jaq standard library (`type`, `add`, `unique`,
  `min`, `test` and the rest). `env` stays unavailable; `debug` and `stderr`
  log nothing and `halt` fails instead of ending the server.
- Remove the fixed 64 MiB local ciphertext admission limit, which stopped raw
  capture even after successful synchronization. Retain existing and pending
  objects; capture continues while disk space is available. Status reports an
  unlimited total budget. Encryption and per-object/query limits are unchanged.
- `scripts/collector-local` reapplies the idempotent `worker/schema.sql` before
  starting the local Worker. Local D1 created before paged trace reads lacked
  `trace_generations`, so every trace read returned HTTP 500.
- `scripts/collector-local` applies pending D1 migrations before starting, and
  serves the Worker code it started with instead of reloading it when the
  checkout changes.

### Removed

- Remove `gently export --discard-oldest`; Gently never discards captured
  traces. An envelope leaves the queue only once delivered, or into quarantine.
  `outbox_cap` is retired: an older config that sets it still loads and the
  value is ignored. The hidden `--preserve-backlog` is still accepted.
- Stop reaping open-span bookkeeping after 24 hours. A tool, turn or subagent
  that closes days later now keeps its original start; a span whose close never
  arrives costs one small local row.
- Drop `idx_spans_trace`, `idx_spans_session` and `idx_spans_tool`. Each is a
  leading prefix of a `*_start` index that serves the same lookups.

## [1.0.0] - 2026-10-09

First release: local-first observational tracing for Claude Code and Codex in
their CLI and desktop coding surfaces, with metadata-only capture by default,
opt-in encrypted raw values and a self-hosted Cloudflare collector. Release
archives cover macOS on Apple silicon and x86_64 Linux. See
[release verification](docs/releases/1.0.0/verification.md) for the evidence.

### Security

- Update rustls to 0.23.45 (RUSTSEC-2026-0285, TLS 1.3 handshake messages
  accepted across encryption levels), quinn-proto to 0.11.15 (RUSTSEC-2026-0185,
  memory exhaustion from out-of-order stream reassembly) and anyhow to 1.0.103
  (RUSTSEC-2026-0190, unsound `Error::downcast_mut`).
- Audit the locked Rust dependencies in CI with a pinned cargo-audit. Every
  RustSec vulnerability or warning fails unless a reviewed, expiring exception
  records it.

### Added

- Add `scripts/native-evidence.py`, which runs one real Claude Code or Codex session
  (CLI or desktop) against isolated state, an enrolled reader and an ephemeral
  local collector, and verifies native receipts, the agent's own MCP query,
  encrypted export, reader decryption and canary absence for release evidence.
- Add an owner-dispatched release workflow for `v*` tags. It builds locked macOS
  arm64 and Linux x86_64 binaries without local source paths, packages
  deterministic archives with `SHA256SUMS` and GitHub build provenance, then
  verifies provenance, checksum, layout, an in-place upgrade from the previous
  version, backup/restore, uninstall and the full CLI/Worker acceptance against
  the released binary. The readiness policy allows it only attestation writes, and
  publication stays a manual owner step.
- Add `gently export --discard-oldest`, the only way to trim queued history to
  `outbox_cap`; it drops the oldest envelopes before each drain, even if delivery fails.
- Add `gently quarantine list`, which prints bounded, payload-free JSON summaries
  of metadata quarantine with a typed category and the collector's HTTP status,
  and `gently quarantine retry --id ID`, which atomically requeues one envelope.
- Add tenant-bound tokenless local query delegation and backlog-preserving launchers.
- Require explicit public-repository review through commit, message and push hooks;
  inspect stored Git objects despite replacement refs and reject captured telemetry,
  reader identities, ciphertext, database/archive contents and local home paths.
- Encrypt raw event fields before local persistence with age and random opaque
  references; cloud sync and explicit reader resolution are separate opt-ins.
- Sign tenant reader manifests, pin owner roots, minimum epochs and exact policy digests locally,
  enforce policy expiry, and manage encrypted reader/owner keys through private
  terminal commands. Support native age recipients across Macs and Linux.
- Store bounded immutable ciphertext in D1 and authorize each host for a tenant,
  device and ingest/read capabilities. Preserve authoritative span/trace ownership
  and bound metadata ingestion to 32 reports per request.

- Render trace waterfalls directly in the Rust CLI with `gently trace --waterfall`
  or `gently waterfall` for JSON on stdin. Include Unicode-aligned labels,
  clipping ellipses, a status legend and trace integrity diagnostics.
- Capture model, session source, effort, close reason, and agent transcript path
  when supplied by the agent's hook payload.
- Return effective bounds for trace rendering: a full-trace window for roots
  and direct-child bounds for other spans.
- Create provisional turn spans when events reference a turn before its opening
  event has arrived.
- Reap open-span tracking rows older than a day.
- Add a persistent export watcher and foreground local service supervision.
- Capture the current Claude Code and Codex hook events, including session end,
  interruption, compaction, and execution-agent context.

### Changed

- Preserve every queued envelope by default: `gently export` no longer trims to
  `outbox_cap`. `--preserve-backlog` is hidden but still accepted. Downgrading to
  an earlier binary brings back default trimming unless `--preserve-backlog` is
  passed, so keep it in launchers until earlier binaries are retired; the bundled
  hook and local launchers still pass it.
- Refresh all 31 observational Claude Code and 12 Codex command-hook registrations,
  including desktop coding runtimes; safely migrate covered legacy Codex JSON handlers.
- Retain immutable event receipts and useful display, instruction, model/cache metadata;
  encrypt complete hook payloads under the existing recipient policy when capture is enabled.
- Preserve provisional tool visibility, invocation IDs and runtime durations; keep tool
  rollups accurate across replay, unfinished invocations and permission observations.
- Replace secret-helper coupling with provider-neutral local launchers and
  credential-free preflight; keep optional foreground Mac provider wrappers.
- Require environment-only client credentials and a per-host Worker secret map.
- Remove public raw-content fingerprints and plaintext debug capture.
- Replace development state with a fresh encrypted-only schema and isolate local
  runtime state by tenant/device; no legacy aliases, readers or migrations.

- Replace the standalone Python waterfall renderer with the native commands.
- Reorganize setup, querying and reference documentation and add troubleshooting.
- Merge report time bounds and choose content by the latest report timestamp.
- Stop immediately on authentication rejection (`401`, `403`), preserving the
  queue for a later authenticated export. Retry transient failures with backoff
  and quarantine unprocessable envelopes (`400`, `413`, `422`).
- Queue one envelope per hook event and reuse export clients in watch mode;
  hooks without a token only queue locally.
- Disable local raw-value capture by default, with a separate opt-in for MCP
  resolution of captured values.
- Document current hook mappings and preserve unset tool status when Codex
  output supplies no typed success or failure signal.

### Fixed

- Protect local collector files with owner-only permissions and disable the
  local Worker's DevTools inspector; bound startup and cleanup after runtime failures.
- Retry query-broker accept failures without stopping export and report its concurrency cap.
- Skip optional linked or foreign-owned Codex JSON migration without changing user files.
- Explain staged whitespace and unavailable remote-history sanity failures without
  printing Git output or weakening publication checks.
- Preserve large integers and precise decimal JSON values in hook payloads;
  valid extreme exponents no longer cause the entire hook to be discarded.
  Keep user object keys literal in hooks, configuration rewrites and local queries.
- Preserve SQLite's POSIX locks during private database and sidecar permission
  checks, preventing concurrent writers from losing WAL shared-memory locks.
- Migrate covered legacy Codex JSON registrations to the canonical inline hooks,
  avoiding duplicate capture through the default Claude adapter while preserving
  user handlers and matcher coverage.
- Identify the exited local service and signal/status in launcher diagnostics,
  with conventional exit codes for signal termination.
- Align the waterfall separator with the header and span timeline borders.
- Keep valid spans eligible for retry after authentication rejection.
- Calculate trace bounds without recursive subtree queries.
- Link tool spans to inferred turns during Codex continuation.
- Emit one inferred parent for activity before the first observed prompt when
  turn IDs are absent, and propagate counter database errors instead of silently
  attaching activity to turn zero.
- Preserve a resumed session's original start and derive its full trace window.
- Scope turn and tool tracking to execution agents while retaining the root
  session trace and nesting lifecycle spans under their parent tools.
- Quarantine malformed outbox JSON without blocking subsequent valid envelopes.
