# CLI reference

`gently` captures hook events, exports queued spans, and queries the collector.
Use `gently --help` or `gently <command> --help` for command syntax;
`gently --version` prints the installed version.

## Connection requirements

| Command | Collector URL and token required? |
| --- | --- |
| `hook` | No. Events queue locally without credentials. |
| `init`, `uninstall`, `status`, `state`, `raw`, `quarantine`, `usage backfill` | No. These use local configuration and files. |
| `waterfall` | No. Reads stdin without loading configuration or local state. |
| `export` | Yes. |
| `traces`, `trace`, `turns`, `spans`, `search`, `semantic`, `stats`, `usage`, `whoami`, `mcp` | URL plus token, or a local query watcher on Unix (`semantic status/clear` are local). |

Set `GENTLY_COLLECTOR_URL` and supply `GENTLY_TOKEN` to the process that exports
or queries. Installing hooks does not supply a token to agent processes.
See [configuration](../getting-started/configuration.md) and
[local setup](../getting-started/local-collector.md) for the collector and credential setup.

## `gently service` (macOS login service)

```sh
gently service install
gently service start
# With distinct GENTLY_TOKEN and GENTLY_READ_TOKEN supplied by your provider:
gently service unlock
gently service status
gently service lock
gently service stop
```

Your credential provider must preserve the configured collector and namespace.
The service rejects mismatches rather than silently redirecting credentials.

The login controller starts **locked** and never stores credentials in its
LaunchAgent configuration. Unlock hands credentials over an owner-only Unix
socket, bound to the configured collector, tenant and device. The controller
keeps them in memory to restart separate children: export receives only the
ingest credential; the read-only query broker receives only the read credential.
Other same-user processes remain within this trust boundary.

Queries and MCP can use the private broker without inheriting either token.
For a visible login reminder with **Unlock Gently** and **Later** buttons:

```sh
gently service install-reminder --project-dir /path/to/your/project \
  --unlock-command /path/to/your/unlock-wrapper
```

The executable unlock wrapper takes no arguments: it obtains credentials using
your chosen provider and invokes `gently service unlock` as a child with distinct
`GENTLY_TOKEN` and `GENTLY_READ_TOKEN`. Gently supplies the configured public
collector, namespace and state-directory environment and uses the selected
project directory. The wrapper must preserve those settings, including after
provider injection. Never put credential values in the wrapper or command arguments.

By default macOS opens the generated `.command` file with its associated terminal.
To choose another terminal, add `--terminal-command /path/to/terminal-wrapper`;
that executable receives the generated script path as its single argument and
must run it in a foreground terminal. No particular terminal, vault helper or
Secure Enclave is required. Only executable paths and public settings are saved.
Commands run only after clicking unlock. While locked, the reminder repeats
hourly. You can also open
**Unlock Gently** from your personal Applications folder at any time. The
reminder is silent while the service is unlocked. Uninstalling the service
removes the reminder registration but retains that clickable application.

Reader decryption remains a separate client-side opt-in. Child failures retry
with a bounded 1–30 second backoff; status reports child PIDs and restart counts.
Credentials are forgotten when locked, stopped, logged out, or the controller
restarts. Unlock again after login or a controller restart. Capture continues
queuing locally while locked; this service never discards queued history.

`stop` unloads the current job; it starts locked again at the next login.
`uninstall` stops it and removes only its managed login registration, not data.
Installation pins this executable's absolute path and the public namespace;
reinstall and stop/start after moving the binary or changing that configuration.
Do not run a separate legacy `export --watch --serve-queries` alongside it.
`service run` is an internal foreground controller useful for Unix diagnostics;
automatic login installation and process-group cleanup are supported on macOS.

## `gently init --claude` / `--codex` / `--antigravity`

Install the hooks and stdio MCP registration for one harness:

```sh
gently init --claude
# Or install into Codex:
gently init --codex
# Or install into Antigravity:
gently init --antigravity
```

With neither flag, `init` selects Claude Code. Run the commands separately to
install multiple integrations.

| Integration | Files updated |
| --- | --- |
| Claude Code | `~/.claude/settings.json` hooks and `~/.claude.json` MCP server |
| Codex | `~/.codex/config.toml` hooks, MCP server, and hook feature setting; covered legacy Gently handlers in `~/.codex/hooks.json` |
| Antigravity | `~/.gemini/config/hooks.json` (`gently` hook set) and `~/.gemini/config/mcp_config.json` MCP server (shared by Antigravity CLI, Antigravity 2.0 and Antigravity IDE) |

Init also creates `<state_dir>/config.toml` if missing, with a localhost
collector URL. It preserves an existing config and avoids duplicate hook
commands. Restart the agent after installation. Codex hooks must be trusted
inside Codex through `/hooks` before they fire.

`--resolve-raw-values` opts the installed MCP server into returning
decrypted, referenced prompt, tool or assistant values. Running init again
without that flag removes the installed resolution setting. This flag does not
enable capture. Read [raw values](../guides/querying-and-mcp.md#raw-values)
before enabling it.

## `gently raw`

Manage encrypted reader identities and signed public enrollment:

```text
gently raw identity --out PATH
gently raw owner-key --recipient AGE_PUBLIC_RECIPIENT [--recipient AGE_PUBLIC_RECOVERY_RECIPIENT] --out PATH
gently raw sign --manifest UNSIGNED_JSON --owner-key OWNER_AGE --identity READER_IDENTITY --out SIGNED_JSON
gently raw trust --manifest SIGNED_JSON --owner-public OWNER_PUBLIC_KEY_BASE64 --out TRUST_JSON
gently raw open --identity READER_IDENTITY < REQUEST_JSON > PLAINTEXT_JSON
gently raw enrollment serve --socket PATH --owner-key OWNER_AGE (--identity PATH | --identity-fd N) --recipient AGE_PUBLIC_RECIPIENT...
gently raw enrollment request --socket PATH --tenant TENANT_ID [< RETAINED_JSON] | WORKSPACE_CONSUMER
```

`identity` obtains a passphrase through a private terminal prompt, writes an
encrypted software identity and prints its public recipient. `owner-key`
encrypts a new signing key to approved public recipients and prints the public
verification key. `sign` explicitly unlocks a reader to access the encrypted
owner key. `trust` verifies policy against an independently checked public
owner root and refuses root replacement, minimum-epoch rollback or a different
manifest at the pinned epoch. Software reading and signing require an attached
private terminal for passphrase entry. Commands
never print private keys or passphrases. Software keys are not hardware bound.

`open` (Unix) reads one JSON request on stdin holding a retained export's
`encrypted_identity` (the sealed run reader), signed `manifest`, `trust` pin
and raw `objects`, unseals the run reader with `--identity` (a Secure Enclave
identity asks for user presence once), checks it against the verified policy,
opens every object against its own authenticated context, reassembles chunked
events and writes the plaintext fields as one JSON document on stdout. Requests
are bounded to 64 MiB and 20,000 objects; nothing is written to disk.

`enrollment serve` (Unix) unlocks the owner key once, through `--identity` or
an inherited private descriptor `--identity-fd`, and answers requests on an
owner-only Unix socket. Each request names a tenant; the service issues a
fresh run-scoped reader identity sealed to the given `--recipient`s with a
signed one-reader manifest and trust pin, or, when the request carries a
retained manifest, trust and sealed identity, resumes that reader at the next
epoch. `enrollment request` connects to that socket and writes the private
handoff to stdout, refusing a terminal; pipe it straight into the workspace
consumer. The service answers one tenant once per run and rejects malformed,
oversized (over 256 KiB) or foreign-user requests without stopping. See
[workspace readers](../guides/encrypted-raw-values.md#workspace-readers-for-disposable-environments).

See [device enrollment](../guides/encrypted-raw-values.md) for setup, native Mac
readers, recovery and the separate capture/sync/resolution opt-ins.

## `gently hook`

```text
gently hook [--harness claude|codex|antigravity]
```

The installed hook reads one harness event as JSON from stdin. `--harness`
defaults to `claude`; Codex installation adds `--harness codex`, and Antigravity
installation adds `--harness antigravity`.
Normally the harness invokes this command, rather than a person.

It records span updates in the local SQLite outbox. With a configured collector
URL and token, it can start a detached exporter. Without them, it queues locally.
Once dispatched, the hook suppresses processing errors so it exits successfully;
argument-parsing errors are separate. It writes nothing to stdout, with one
exception: on `SessionStart`, when export has been stalled longer than
`stale_export_warning_hours` (default 6; `0` disables), it prints a single
`{"systemMessage": "..."}` JSON line that Claude Code and Codex show to you. See
[Export stalled](../guides/troubleshooting.md#export-stalled).

## `gently export`

```sh
gently export
gently export --watch --interval-secs 2
# Enable tokenless desktop MCP and CLI queries on Unix:
gently export --watch --serve-queries
```

Without `--watch`, drain the queued envelopes and exit. With
`sync_raw_values` enabled, also upload retained ciphertext; no reader key is
needed. Watch mode continues
polling for new events. `--interval-secs` defaults to `2` and accepts `1` through
`60`; it controls watch polling, not request timeout. Stop the watcher with Ctrl+C.

A lock permits one exporter per tenant/device runtime directory. A one-shot export exits
successfully if the lock is already held; a second watcher returns an error.
The process needs an available collector token and never unlocks a secret store
itself. A foreground launcher can unlock once and pass the token to the watcher,
allowing hooks without tokens to keep recording locally.

With `--serve-queries`, tokenless query clients automatically use the private
`<state_dir>/tenants/<tenant_id>/devices/<device_id>/query.sock`. They must share
the state directory, tenant, device and collector URL.
The watcher forwards only read-only metadata queries and ciphertext downloads,
and keeps its credential in memory. Reader decryption remains explicit.
The flag requires `--watch` and Unix. Socket requests are limited to 64 KiB,
collector metadata responses to 8 MiB and ciphertext responses to 1 MiB, with at most 16 concurrent requests and the
configured query timeout. Ctrl+C removes the socket; a restart recovers stale
sockets after abrupt termination. See [security and privacy](../concepts/security-and-privacy.md).

With `--serve-queries`, a supervisor can additionally hand the watcher an
encrypted reader identity on an inherited private file descriptor with
`--identity-fd N` (`N` is 3 or higher). The watcher unlocks it once in memory
and then resolves raw values on behalf of tokenless socket clients that have
`resolve_raw_values` enabled but no `raw_identity` of their own. The identity
never touches a pathname or the environment, and a client that is not opted in
still receives metadata only. Without `--identity-fd`, socket clients resolve
raw values with their own configured reader, as before.

Authentication failures (`401` or `403`) stop export and retain queued rows.
Retryable failures use backoff: one-shot export attempts up to three drains;
a watcher continues retrying, with delay capped at 30 seconds. Malformed queued
JSON and rejected envelopes can be quarantined. An envelope is quarantined as a
whole, including any valid sibling spans it contains.

Export never discards queued history; there is no trimming option. Storage can
grow without a limit under an outage; monitor queue depth and disk use.

Earlier versions trimmed to `outbox_cap` unless `--preserve-backlog` was passed.
The option is hidden but still accepted and has no effect.
A launcher that might run an earlier version should keep passing it; the bundled
hook and local launchers do.

## `gently quarantine`

`gently quarantine list --limit 100 --after-id 0` returns bounded JSON summaries
for the current local tenant/device namespace: `id`, `bytes`,
`quarantined_unix_nano`, `category` and `http_status`. The category is
`invalid_json` (malformed queued bytes), `collector_rejection` (the collector
returned the `http_status`, such as 409 or 413) or `other` (a reason this version
does not recognize); `http_status` is `null` unless the collector rejected the
row. It never prints retained payloads or stored reason text. Use the
last ID as `--after-id` to continue. `gently quarantine retry --id 1` atomically
requeues one envelope without sending or decrypting it. Correct the underlying
issue, then use `gently export`; collector authentication and tenant checks still
apply. Retry of an absent/already retried row fails explicitly. Ciphertext retry
remains `gently export --retry-raw-quarantine`.

## `gently status [--json | --check]`

Print the export state first, then local queue depth, quarantine count, configured collector URL, transport
preference, consecutive failures, last attempt, last success, and last error.
It does not contact the collector or verify that a token works. Capture health is
separate from export health: it reports the last capture time and outcome, plus
lifetime counts for each fixed outcome category:

- `encrypted`, `metadata_only`: the event was kept as configured.
- `policy_unavailable`, `policy_expired`, `oversized`, `raw_capacity`,
  `seal_failed`, `raw_store_failed`: the metadata event was kept, but its
  ciphertext was not, because of missing or expired recipient policy, content
  over the size limit, a legacy raw byte budget, an encryption error, or a local
  storage error while writing the ciphertext.
- `invalid_hook`, `capture_failed`: the event was lost, because the hook payload
  could not be parsed or the event could not be stored.

`capture_degraded` is true when the last outcome is outside the first group, or
when recipient policy is unavailable or expired. Recipient policy is verified
using only public files, with a seven-day expiry warning; status never unlocks a
reader.

The first row, `export_state`, is `idle` (nothing queued), `flowing` (queued but
draining or young) or a `STALLED: ...` summary: the oldest queued span is more
than one hour old and no export has succeeded within the last hour. See
[Export stalled](../guides/troubleshooting.md#export-stalled).

`--check` prints nothing and exits 0 when export is idle or flowing. When it is
stalled it writes the summary to stderr and exits 3, so a scheduler can alert on
it. When the queue drains but envelopes sit in quarantine (the collector
refused them, so they were not delivered) the state is `rejecting` and it exits
4. Other errors exit 1. It cannot be combined with `--json`.

`--json` prints one object with `capture`, `policy`, `export` and `raw` sections,
without raw payloads or exporter error strings. `export` includes `state`
(`idle`, `flowing`, `stalled` or `rejecting`) and `oldest_pending_unix_nano` (`null` when
nothing is queued) beside `pending`, `quarantined`, `consecutive_failures`,
`last_attempt_unix_nano` and `last_ok_unix_nano`. `raw` contains `objects`,
`bytes`, `pending`, `pending_bytes`, `delivered`, `delivered_bytes`,
`quarantined`, `quarantined_bytes`,
`last_rejection_status` (HTTP status or `null`), `budget_bytes` (`null`,
meaning no fixed total limit) and `retention` (always `keep_forever`; Gently
never deletes captured data). A `database` section reports `file_bytes`,
`free_bytes` and `auto_vacuum` (`incremental` or `none`). Text output reports
`raw_budget_bytes` as `unlimited`, `raw_retention` as `keep forever`, and
`db_bytes`, `db_free_bytes` and `db_auto_vacuum`. Existing ciphertext is retained, and capture continues while disk
space is available. Historical `raw_capacity` counts remain visible after an
upgrade; the fixed 64 MiB admission limit is no longer enforced.

The capture-health table is an additive encrypted-schema-2 extension and
preserves existing queued state. Failures before the state database can be opened
cannot be recorded there.

## `gently traces`

List trace summaries in a table, or use `--json` for JSON:

```sh
gently traces --limit 10 --harness codex --order last_activity
gently traces --session-id SESSION_ID --json
```

Accepted flags: `--limit`, `--offset`, `--harness`, `--session-id`, `--device-id`, `--cwd`, `--model`, `--has-errors`, `--min-turns`, `--last`, `--since`, `--until`, `--order`, and `--json`. The table includes a `turns` column (`-` from a collector that predates turn queries). Harness values recorded by the adapters are `claude-code`, `codex` and `antigravity`.

The Worker defaults to 50 rows and caps `--limit` at 1,000; `--offset` accepts `0..=10,000`. Default order is `start_desc`. Other orders are `start_asc`, `last_activity`, `last_activity_desc`, and `last_activity_asc`; `last_activity` means descending. `--last 7d|24h|30m` resolves relative windows (overriding `--since`); `--since` and `--until` accept ISO-8601 dates/timestamps, durations, or decimal Unix nanosecond strings. See [query semantics](../guides/querying-and-mcp.md#filters-limits-and-ordering) for how filters affect summaries.

## `gently turns <trace_id>`

List the turns (one user prompt and everything it caused) of a trace:

```sh
gently turns TRACE_ID
gently turns TRACE_ID --json --limit 5 --order start_desc
```

Accepted flags: `--last`, `--since`, `--until`, `--limit` (default and cap 1,000), `--order` (`start_asc` default or `start_desc`), and `--json`. The table shows `ordinal`, `turn_id`, `start`, `duration`, `spans`, `tools` and `errors`; `-` marks a missing value. Turns known only from hook receipts have no ordinal. Current adapters synthesize scoped `turn:<n>` ids for counter-keyed Claude and Antigravity turns; only historical pre-upgrade rows carry no turn id. An old collector answers 404.

## `gently trace <trace_id>`

```sh
gently trace TRACE_ID
gently trace TRACE_ID --json
gently trace TRACE_ID --waterfall
gently trace TRACE_ID --turn 3
gently trace TRACE_ID --turn TURN_ID --json --raw
gently trace TRACE_ID --json --page-limit 50 --cursor NEXT_CURSOR
```

The default is an indented span tree: each line shows an indent, the first eight
characters of the span id, the offset from the earliest start, name, status,
duration and tool. `--json` prints the span-row array; `--waterfall` prints a
timing chart and integrity report. These flags are mutually exclusive. Copy a
trace ID from `gently traces`; a whole-trace read has no row-limit flag.

- `--turn` reads one turn. A decimal integer (1-based `1`, `2`, ... or negative from the end like `-1`) is an ordinal from `gently turns` (resolved through the turns query; if subagent scopes repeat an ordinal, the first match in start order wins). Any other value is a turn id. `--turn <turn_id>` is the unambiguous form.
- `--page-limit N` (1 to 100) and `--cursor` read a single page and print
  `{rows, next_cursor, complete}`. Both require `--json`, exclude `--waterfall`,
  and do not retry when the trace changes; restart without a cursor.
- `--raw` decrypts raw values into `attrs_json`. It needs an enabled reader
  (`resolve_raw_values`); otherwise the command fails before querying. Without
  `--raw` no value is decrypted, even on an enabled reader. Raw reads of a
  whole trace stop at 8 MiB; read one turn instead.

## `gently waterfall`

Render saved or piped span rows without a collector, token, or configuration:

```sh
gently waterfall < trace.json
gently trace TRACE_ID --json | gently waterfall
```

Input must be a JSON span array in the `gently trace --json` format, rather than
an OTLP export envelope. The pipeline's first command needs a token or a local query watcher.

The chart uses 56 timing columns, indented 26-column Unicode labels, ellipses
for clipped names, and a status legend. It prefers effective bounds when present,
including zero, and otherwise uses raw bounds. Root and sibling order follows
raw start times.

Integrity checks report session-root presence, resolved parent links, negative
raw durations, and temporal nesting with 2 ms of slack. An unclosed parent has
no enforced upper bound. Failed checks remain diagnostics in successful output;
they do not prove whether all events were captured. Empty or malformed input,
invalid timestamps, duplicate span IDs, and parent cycles return an error.

## `gently spans`

```sh
gently spans --trace-id TRACE_ID --tool-name Bash --order start_asc
gently spans --status 2 --kind 3 --limit 100 --json
```

Accepted flags: `--trace-id`, `--turn-id`, `--raw`, `--session-id`, `--harness`, `--tool-name`, `--tool-category`, `--name`, `--status`, `--kind`, `--last`, `--since`, `--until`, `--limit`, `--offset`, `--order`, `--compact`, and `--json`. `tool_name` and `name` accept exact names, comma-separated lists, or `*` wildcards; `--status` normalizes `0`/`unset`, `1`/`ok`, and `2`/`error`. Gently uses kind `1` for internal spans (session, turn, agent) and `3` for tool/client spans. `--turn-id` is an exact turn id; `--raw` decrypts raw values as for `gently trace`. An old collector ignores `--turn-id` silently.

The Worker defaults to 50 rows, caps `--limit` at 1,000 (`--offset` up to `10,000`), and sorts by `start_desc`; `start_asc` is also supported. Results are a limited search, not a complete trace. Use `gently trace TRACE_ID` to retrieve that trace's full rows.

## `gently search <QUERY>`

```sh
gently search "wrangler" --metadata --last 7d --json
gently search "bulk stanza unwrap Secure Enclave" --semantic --limit 5 --json
gently search "mutex.*deadlock" --regex --cwd /workspace/gently
```

Search across spans either via direct D1 public metadata (`--metadata`, no raw decryption required), bounded live decryption in RAM (default literal/regex grep), or local MTPLX `0.6B` semantic ranking + `GSV2` encrypted vector shards (`--semantic`). Accepted flags include `--metadata`, `--semantic`, `--shards-only`, `--no-rerank`, `--no-index`, `--regex`, `--case-sensitive`, `--trace-id`, `--session-id`, `--harness`, `--cwd`, `--tool-name`, `--tool-category`, `--status`, `--last`, `--since`, `--until`, `--limit`, `--max-spans`, and `--json`.

## `gently semantic`

```sh
gently semantic index [--scope canonical|turns|all] [--rebuild] [--last WINDOW] [--harness ...] [--cwd ...]
gently semantic status [--json]
gently semantic compact [--prune-old-models] [--json]
gently semantic clear [--json]
gently semantic eval <SUITE_JSON> [--shards-only] [--no-rerank] [--include-snippets] [--limit N] [--json]
```

Manage and evaluate local `GSV2` age-sealed semantic vector shards in `state.db`. `index` defaults to incremental full-history backfill (`--scope canonical`: `turn:*` + `status=2`) using single-tap bulk header stanza unwrap (up to 25,000 objects / 12 MiB SE phase-1 session bytes) while streaming payloads and assembling >256 KiB chunked raw objects. Unfiltered `index` maintains `semantic_watermarks` (never set by `--last`, filtered `--cwd`/`--harness` runs, or truncated searches). `eval` benchmarks suites in one reader prompt with plaintext snippets omitted by default.

## `gently stats`

```sh
gently stats
gently stats --json
```

Return span counts, error counts, and mean raw duration per tool, ordered by span
count descending. `--trace-id` limits the rollup to one trace and `--turn-id`
(which requires `--trace-id`) to one turn. There are no other filters or
percentile metrics. An old collector ignores both silently.

## `gently usage`

```sh
gently usage                                   # by model, all time
gently usage --by day --last 30d --order key   # a timeline
gently usage --by session --last 7d --order cache_read --limit 10
gently usage --by turn --session-id SESSION_ID
gently usage --by agent_type,model --harness claude-code
gently usage --by session --prices ~/prices.json --order cost
gently usage --json
```

Where did the tokens go: one row per group of API responses, with uncached
input, cache read, cache write, output and reasoning kept apart (cache reads
are usually most of the tokens, so a single total misleads), the largest
prompt, and how many calls sent more than 200k. A summary line gives the
totals and the cache-read share. `--by` takes up to four of `harness`, `model`,
`session`, `turn`, `agent_type`, `agent`, `cwd`, `day` and `week` (default
`model`). Filters: `--last 7d|24h|90m` or `--since`/`--until` (decimal Unix
nanoseconds), `--harness`, `--session-id`, `--trace-id`, `--turn-id`,
`--model`, `--agent main|subagent` and `--cwd`. `--order` takes `tokens`
(default), `calls`, `input`, `cache_read`, `cache_write`, `output`,
`reasoning`, `prompt_max`, `over_200k`, `key` (by group, for timelines) or
`cost`. `--limit` caps the groups (default 50); the summary always covers every
matching call. The fields and their Claude/Codex normalisation are in the
[Worker reference](worker.md#token-usage-rollups). Each API response counts
once, even when two sessions recorded it.

Gently has no built-in prices. With a price table, `--prices FILE` or
`usage-prices.json` in the state directory, each group also gets
`estimated_usd`, labelled `configured`:

```json
{"usd_per_million_tokens": {
  "example-model-large": {"input": 5, "cache_read": 0.5, "cache_write_5m": 6.25, "cache_write_1h": 10, "output": 25},
  "example-model-*":     {"input": 1, "cache_read": 0.1, "cache_write_5m": 1.25, "cache_write_1h": 2, "output": 5}
}}
```

An exact model name wins over the longest matching `prefix*`. Cache writes
with no TTL (Codex) take the 5m rate; reasoning is priced as output. Calls of
models missing from the table are never priced and never silently dropped from
a figure: a group, or the total, that includes any of them has no
`estimated_usd` (`null` in JSON, `-` in the table) rather than a partial sum.
Each group and the totals carry `unpriced_calls` and `unpriced_tokens` (prompt
plus output tokens of those calls, zero when fully priced), and the report's
`pricing` lists the unpriced models. `--order cost` puts groups without a
figure last, in the usual group order. Rates are
flat: the table cannot express long-context surcharges, so read
`calls_over_200k` alongside the figure. Weighting needs every group split by
model, so a rollup of more than 1,000 such groups is refused; narrow it.

When no usage was ever recorded, the command says so and how to enable
capture instead of printing zeros. A collector or local query watcher older
than this release is named as the thing to restart.

To check that capture is complete rather than only present, compare the
recorded responses with the harnesses' own rollouts and transcripts:
`python3 scripts/usage-completeness.py --query --since INSTALL_TIME` (see
[Verify token usage capture](../guides/troubleshooting.md#verify-token-usage-capture)).

## `gently usage backfill`

```sh
gently usage backfill --dry-run --exclude-cwd CLIENT
gently usage backfill --exclude-cwd CLIENT
gently usage backfill --harness codex --since 2026-09-01 --until 2026-12-01
gently usage backfill --dry-run --json
```

Record the token usage the harnesses already wrote to disk: Claude Code
transcripts, Codex rollouts, and Antigravity transcripts, which live capture
misses for any session that ran before install. Running the command is the
consent to read those files. It neither reads nor changes `capture_usage`. It
only reads transcripts, rollouts, and Antigravity's read-only summary DB and
never writes under the harness directories.

| Flag | Meaning |
| --- | --- |
| `--harness claude\|codex\|antigravity` | Only this harness. Default: all. |
| `--exclude-cwd VALUE` | Repeatable, case-insensitive substring; see below. |
| `--since WHEN`, `--until WHEN` | Window `[since, until)`. `WHEN` is `YYYY-MM-DD` (UTC midnight) or `YYYY-MM-DDTHH:MM:SSZ`. |
| `--dry-run` | Print what would be recorded; write nothing. |
| `--json` | Print the summary, with per-session counts, as JSON. |
| `--claude-dir DIR` | Default `$CLAUDE_CONFIG_DIR` or `~/.claude`; reads `projects/`. |
| `--codex-home DIR` | Default `$CODEX_HOME` or `~/.codex`; reads `sessions/` and `archived_sessions/`, plain `.jsonl` or zstd `.jsonl.zst`. |
| `--gemini-dir DIR` | Default `~/.gemini` (or a single surface directory containing `brain/`); reads `brain/<conv>/.system_generated/logs/transcript.jsonl` and best-effort read-only `conversation_summaries.db`. |

It records the same `model_request` spans live capture produces. Claude uses
live capture's own parser and crediting: a response is the span of the line's
`sessionId` and `message.id`, and a copy in another session's transcript is
marked `gently.usage.copied`. Subagent transcripts
(`<session>/subagents/agent-<id>.jsonl`) and workflow agents
(`<session>/subagents/workflows/<run>/agent-<id>.jsonl`) give the agent id and,
from the `.meta.json` beside them, the agent type. A turn id is set only from
turns Gently recorded locally, never guessed. Codex gets one span per rollout
`token_usage_record`, keyed by `response_id`; `event_msg/token_count` is never
read. A spawned subagent's agent id is its thread id and its type its role (or
`default`), a guardian auto-review's type is `guardian`, and a compaction
response gets `gently.request_kind = compaction`. Antigravity gets one span per
`PLANNER_RESPONSE` and `CHECKPOINT` line, keyed by `ag:<conv>:<step_index>`,
with parent-conversation links, subagent `agent_name`, and workspace `cwd`
resolved read-only from `conversation_summaries.db` (compaction checkpoints get
`gently.request_kind = compaction` and inherit the preceding model). A response
already captured live is one response with the live attribution, in either
order. See [S10 design](../plans/2026-11-30-capture-completeness.md#s10-usage-backfill).

`--exclude-cwd` matches case-insensitively, both as typed and in Claude's
folder-name encoding (every character that is not a letter or digit becomes
`-`), so a full path such as `/work/client.co` also matches the project folder
`-work-client-co`. A directory or file whose path matches is skipped before it
is opened or listed. A Claude response whose line cwd matches is dropped. A
Codex rollout's path does not name its cwd, so a rollout is read up to its
first `session_meta` line (its first line in every rollout observed); when that
thread's cwd matches, nothing more is read and nothing of it is kept, printed
or counted. A record whose turn cwd matches is dropped. The encoded match can
only leave more out. Only ids and counts are printed.

Rows go through the normal outbox, at most 32 spans and 768 KiB each, in short
transactions with a pause between them so hooks are not starved. Queued span
ids are remembered locally, so an interrupted run (Ctrl-C, crash) resumes and a
re-run queues nothing. Responses live capture already read are counted as
already recorded, not queued. A Claude main transcript read cleanly to its end
moves its live cursor forward, so live capture does not read it again. The
command starts the exporter if none is running. Progress goes to stderr, at
most once a second.

The dry run prints, per harness: files read, not modified since `--since`,
skipped unopened and unreadable; sessions; responses (counted
once per call key, as the collector counts them, with the span count); already
recorded; would record; left out by `--exclude-cwd` and the window; duplicate
copies; lines longer than 16 MiB, skipped without being held in memory; and
token totals as `gently usage` shows them.

| Exit | Meaning |
| --- | --- |
| 0 | Done. |
| 2 | Partial: some files were unreadable; the rest are recorded. Run again. |
| 3 | Nothing to do: every response found is already recorded. |
| 1 | An error, such as no configuration or state store. |

Upgrade the collector together with the CLI: with an older collector a live
Codex report that arrives after a backfill of the same response may not replace
it. The response still counts once. After the run, wait for `gently status` to
show the backlog drained, then check completeness (see
[Verify a backfill](../guides/troubleshooting.md#verify-a-backfill)):

```sh
python3 scripts/usage-completeness.py --query --since 2026-09-01 --backfill --exclude-cwd CLIENT
```

## `gently whoami --pane <pane>`

```sh
gently whoami --pane '%42'
gently whoami --pane '%42' --json
```

Find the newest captured span whose `gently.tmux_pane` resource attribute
matches the pane. This is a collector query, not a local process or tmux lookup.
It searches the most recent 1,000 spans in the configured tenant, so a stale match
can remain and an older match can fall outside the search window.

Default output is just the matching session ID, or nothing when no session ID
is found. JSON includes `tmux_pane`, `session_id`, `trace_id`, `cwd`, and
`transcript_path` for a match. Without a match it returns the pane and a null
`session_id`. Optional context fields can be null.

This command is unrelated to the Worker's `/v1/whoami` transport probe.

## `gently mcp`

Run the newline-delimited JSON-RPC stdio server. Init registers this command
with the harness. The process requires a collector URL and either a token
or, on Unix, the local query watcher at startup, even for `response_fields`.

Tools, examples, local `jq` behavior, and raw-value resolution are documented in
[querying and MCP](../guides/querying-and-mcp.md).

## Source

[Command parsing](https://github.com/JamieAP/gently/blob/main/crates/gently-cli/src/main.rs) and
[query rendering](https://github.com/JamieAP/gently/blob/main/crates/gently-cli/src/cmd_query.rs) define this interface.

## `gently state` and `gently uninstall`

`state backup PATH` creates a consistent owner-only namespace-pinned backup,
including live WAL state; `state restore PATH` accepts supported encrypted backups
into a missing database in the same tenant/device namespace. Both operate without
unlocking a reader. Backups contain private metadata and require private storage.
`state compact` rebuilds `state.db` with a full `VACUUM` to return free pages to
the filesystem and switch an older database to incremental auto-vacuum. It
deletes no rows. It blocks all hook writes while it runs and needs free disk
about the size of the database, so stop agents first; it refuses to run while an
exporter is active. Backup reports private temporaries left by an interrupted backup in the
destination directory; `state backup --remove-stale PATH` deletes only exact
owner-only Gently temporaries and leaves lookalikes for review.

`uninstall --codex`, `uninstall --claude` and `uninstall --antigravity` remove only the current executable's
exact managed registrations, preserving custom hooks, state and keys. Use the
installed executable before removing its binary. See
[installation and recovery](../guides/installation-and-recovery.md).
