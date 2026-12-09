# Changelog

Notable changes are recorded here using [Keep a Changelog](https://keepachangelog.com/).
Gently follows [Semantic Versioning](https://semver.org/) from 1.0.0; pending
changes appear under Unreleased.

## [Unreleased]

### Removed

- Remove `gently export --discard-oldest`; Gently never discards captured
  traces. An envelope leaves the queue only once delivered, or into quarantine.
  `outbox_cap` is retired: an older config that sets it still loads and the
  value is ignored. The hidden `--preserve-backlog` is still accepted.
- Stop reaping open-span bookkeeping after 24 hours. A tool, turn or subagent
  that closes days later now keeps its original start; a span whose close never
  arrives costs one small local row.

### Added

- Add Google Antigravity support across Antigravity CLI (`agy`), Antigravity
  2.0 and Antigravity IDE (`gently.harness = "antigravity"`): new
  `gently_harness::Antigravity` adapter for `SessionStart`, `PreInvocation`,
  `PostInvocation`, `PreToolUse`, `PostToolUse` and `Stop` (with subagent
  scoping via `rootConversationId`, allowlisted `terminationReason` status
  mapping, and encrypted raw capture for `lastUserInput`, `toolCall.args`,
  `result` and `error`), `gently init --antigravity` / `gently uninstall
  --antigravity` managing `~/.gemini/config/hooks.json` and
  `~/.gemini/config/mcp_config.json`, `--harness antigravity` on `hook`,
  `capture`, `traces`, `spans` and MCP tools, collector metadata guards for
  `lastUserInput`/`result`, and `.gemini`/Antigravity payload coverage in the
  public-repo sanity gate.
- Add `gently raw identity --plain` and `GENTLY_READER_IDENTITY` launcher
  support so a vault-held software reader can be handed over a private pipe to
  `gently export --serve-queries --identity-fd` without writing key material to
  disk or exposing it in child environments. Broker `raw_resolve` requests now
  audit the calling peer's PID and outcome to `export.log`.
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

### Fixed

- Record the executing subagent's id as `gently.agent_id` on Codex spans, matching
  Claude Code, so queries can filter by subagent. Checked against Codex 0.160.0
  and 0.163.0, which send the child thread id as `agent_id` (with `agent_type`)
  on tool and turn hooks inside thread-spawned subagents; those hooks nest under
  the subagent's `agent:<id>` span. Spans captured by earlier builds stay
  attached to the root turn.

### Security

- Support a separately scoped read credential, reject non-loopback plaintext
  HTTP, and add opt-in mandatory credential expiry and fail-closed Cloudflare
  rate-limit bindings. Local legacy credential setups remain supported.
- Update rustls to 0.23.46 (RUSTSEC-2026-0346 to 0349, including an
  unauthenticated ServerHello downgrade to classical key exchange and TLS
  secrets in `Debug` output) and quinn-proto to 0.11.19 (RUSTSEC-2026-0338 to
  0342). quinn-proto now uses rand 0.10.

### Changed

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

### Removed

- Drop `idx_spans_trace`, `idx_spans_session` and `idx_spans_tool`. Each is a
  leading prefix of a `*_start` index that serves the same lookups.

### Fixed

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
